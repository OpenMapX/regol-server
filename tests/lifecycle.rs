mod common;

use std::{
    fs::{self, File},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

use axum::http::StatusCode;
use regol_server::{
    builder::{self, Build, Env, SystemEnv},
    config::Config,
    interpreter::{self, Interpreter, Limits, Outcome},
    library::{BuildState, LibraryHandle, Lifecycle, Poll, Progress, Recorded, STATE_FILE, State},
};

const QUERY: &str = "[out:json];node[amenity=fuel](51.16,6.60,51.24,6.80);out body;";

/// Copies the fixture GOL instead of building, and counts the builds.
#[derive(Clone)]
struct MockEnv {
    now: Arc<Mutex<SystemTime>>,
    free: Arc<AtomicU64>,
    builds: Arc<AtomicUsize>,
    fail: Arc<AtomicBool>,
    panic: Arc<AtomicBool>,
    block_publication: Arc<AtomicBool>,
    stop_on_sync: Arc<OnceLock<Arc<AtomicBool>>>,
    fixture: Option<PathBuf>,
}

impl MockEnv {
    fn new() -> Self {
        Self {
            now: Arc::new(Mutex::new(
                SystemTime::UNIX_EPOCH + Duration::from_secs(1_765_000_000),
            )),
            free: Arc::new(AtomicU64::new(u64::MAX)),
            builds: Arc::new(AtomicUsize::new(0)),
            fail: Arc::new(AtomicBool::new(false)),
            panic: Arc::new(AtomicBool::new(false)),
            block_publication: Arc::new(AtomicBool::new(false)),
            stop_on_sync: Arc::default(),
            fixture: None,
        }
    }

    fn builds(&self) -> usize {
        self.builds.load(Ordering::SeqCst)
    }

    fn advance(&self, by: Duration) {
        *self.now.lock().unwrap() += by;
    }
}

impl Env for MockEnv {
    fn now(&self) -> SystemTime {
        *self.now.lock().unwrap()
    }

    fn free_space(&self, _: &Path) -> std::io::Result<u64> {
        Ok(self.free.load(Ordering::SeqCst))
    }

    fn sync_gol(&self, file: &File) -> std::io::Result<()> {
        file.sync_all()?;
        if let Some(stop) = self.stop_on_sync.get() {
            stop.store(true, Ordering::Release);
        }
        Ok(())
    }

    fn build(&self, job: Build<'_>) -> Result<(), String> {
        let out = job.out();
        self.builds.fetch_add(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst) {
            return Err("mock build failure".into());
        }
        if self.panic.load(Ordering::SeqCst) {
            panic!("mock build panic");
        }
        if self.block_publication.load(Ordering::SeqCst) {
            let state = job.staging.path().parent().unwrap().join(STATE_FILE);
            fs::remove_file(&state).unwrap();
            fs::create_dir(&state).unwrap();
        }
        std::fs::copy(
            self.fixture
                .as_deref()
                .unwrap_or_else(|| common::fixture_path()),
            out,
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }
}

struct Setup {
    _dir: tempfile::TempDir,
    config: Config,
    handle: Arc<LibraryHandle>,
    progress: Arc<Progress>,
}

impl Setup {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("osm")).unwrap();
        let config = Config {
            osm_source: dir.path().join("osm/data.osm.pbf"),
            data_dir: dir.path().join("data"),
            listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            max_timeout_seconds: 180,
            max_concurrent_queries: 2,
            queue_wait_seconds: 15,
            build_memory_mib: 1024,
            build_timeout_seconds: 120,
            source_poll_seconds: 300,
        };
        let setup = Self {
            _dir: dir,
            config,
            handle: Arc::new(LibraryHandle::default()),
            progress: Arc::new(Progress::default()),
        };
        setup.replace_source(b"version 1");
        setup
    }

    fn lifecycle<E: Env>(&self, env: E) -> Lifecycle<E> {
        Lifecycle::new(
            self.config.clone(),
            Arc::clone(&self.handle),
            Arc::clone(&self.progress),
            env,
        )
        .unwrap()
    }

    /// Write a new source file and rename it over the old one: a new inode, as a relink gives.
    fn replace_source(&self, contents: &[u8]) {
        let temporary = self.config.osm_source.with_extension("new");
        std::fs::write(&temporary, contents).unwrap();
        std::fs::rename(&temporary, &self.config.osm_source).unwrap();
    }

    fn served_gol(&self) -> Option<String> {
        self.handle.current().map(|served| served.gol.clone())
    }

    fn gol_path(&self, name: &str) -> PathBuf {
        self.config.data_dir.join(name)
    }

    /// Build and serve a first GOL with the mock.
    fn serving(&self, env: &MockEnv) -> Lifecycle<MockEnv> {
        let mut lifecycle = self.lifecycle(env.clone());
        lifecycle.start();
        assert_eq!(lifecycle.poll(), Poll::Built);
        lifecycle
    }
}

fn query(served: &regol_server::library::Served) -> usize {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap();
    let request = interpreter::compile(QUERY).unwrap();
    let deadline = interpreter::Deadline::new(std::time::Instant::now(), Duration::from_secs(60));
    match interpreter::run(served, request, &deadline, &pool) {
        Outcome::Elements(body) => {
            let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
            value["elements"].as_array().unwrap().len()
        }
        _ => panic!("the query did not return elements"),
    }
}

#[test]
fn first_start_builds_and_serves() {
    let setup = Setup::new();
    std::fs::copy(common::fixture_pbf(), &setup.config.osm_source).unwrap();
    let env = SystemEnv {
        exe: PathBuf::from(env!("CARGO_BIN_EXE_regol-server")),
    };
    let mut lifecycle = setup.lifecycle(env);
    lifecycle.start();
    assert!(setup.handle.current().is_none());

    assert_eq!(lifecycle.poll(), Poll::Built);
    let served = setup.handle.current().expect("a GOL in service");
    assert!(query(&served) > 0);
    // The fixture's header has no replication timestamp, so the mtime stands in.
    assert_eq!(
        builder::replication_timestamp(&mut File::open(&setup.config.osm_source).unwrap()).unwrap(),
        None
    );
    let mtime = std::fs::metadata(&setup.config.osm_source)
        .unwrap()
        .modified()
        .unwrap();
    let expected = builder::rfc3339(mtime);
    assert_eq!(served.timestamp_osm_base, expected);
    assert!(served.timestamp_from_mtime);

    let state = State::load(&setup.config.data_dir).unwrap().unwrap();
    assert_eq!(state.gol, served.gol);
    assert!(state.gol.starts_with("osm-") && state.gol.ends_with(".gol"));
    assert_eq!(state.fingerprint, builder::fingerprint());
    assert_eq!(state.source.replication_timestamp, expected);
    assert_eq!(setup.progress.get(), BuildState::Idle);
    assert_eq!(lifecycle.poll(), Poll::Unchanged);
}

#[test]
fn restart_with_state_serves_immediately() {
    let setup = Setup::new();
    let env = MockEnv::new();
    drop(setup.serving(&env));
    let built = setup.served_gol().unwrap();

    let restarted = Setup {
        handle: Arc::new(LibraryHandle::default()),
        progress: Arc::new(Progress::default()),
        ..setup
    };
    let mut lifecycle = restarted.lifecycle(env.clone());
    lifecycle.start();
    assert_eq!(restarted.served_gol(), Some(built));
    assert_eq!(lifecycle.poll(), Poll::Unchanged);
    assert_eq!(env.builds(), 1);
}

#[test]
fn changed_inode_triggers_rebuild_after_two_stable_polls() {
    let setup = Setup::new();
    let env = MockEnv::new();
    let mut lifecycle = setup.serving(&env);
    let first = setup.served_gol().unwrap();

    setup.replace_source(b"version 2");
    assert_eq!(lifecycle.poll(), Poll::Pending);
    assert_eq!(env.builds(), 1);
    assert_eq!(lifecycle.poll(), Poll::Built);
    assert_eq!(env.builds(), 2);
    let second = setup.served_gol().unwrap();
    assert_ne!(first, second);
    assert!(
        setup.gol_path(&first).exists(),
        "retain the previous generation"
    );
    assert_eq!(lifecycle.poll(), Poll::Unchanged);

    // A source that changes again between polls waits for a stable one.
    setup.replace_source(b"version 3");
    assert_eq!(lifecycle.poll(), Poll::Pending);
    setup.replace_source(b"version 4");
    assert_eq!(lifecycle.poll(), Poll::Pending);
    assert_eq!(lifecycle.poll(), Poll::Built);
    assert_eq!(env.builds(), 3);
    assert!(!setup.gol_path(&first).exists());
    assert!(setup.gol_path(&second).exists());
}

#[test]
fn missing_source_is_unchanged() {
    let setup = Setup::new();
    let env = MockEnv::new();
    let mut lifecycle = setup.serving(&env);
    let gol = setup.served_gol().unwrap();

    std::fs::remove_file(&setup.config.osm_source).unwrap();
    assert_eq!(lifecycle.poll(), Poll::SourceMissing);
    assert_eq!(lifecycle.poll(), Poll::SourceMissing);
    assert_eq!(env.builds(), 1);
    assert_eq!(setup.served_gol(), Some(gol));
    assert_eq!(setup.progress.get(), BuildState::Idle);

    // The relinked file is a change like any other.
    setup.replace_source(b"version 2");
    assert_eq!(lifecycle.poll(), Poll::Pending);
    assert_eq!(lifecycle.poll(), Poll::Built);
}

#[test]
fn fingerprint_change_rebuilds() {
    let setup = Setup::new();
    let env = MockEnv::new();
    drop(setup.serving(&env));
    let old = setup.served_gol().unwrap();
    let mut state = State::load(&setup.config.data_dir).unwrap().unwrap();
    state.fingerprint = "regol-server 0.0.0; regol 0.0.0".into();
    state.store(&setup.config.data_dir).unwrap();

    let mut lifecycle = setup.lifecycle(env.clone());
    lifecycle.start();
    // The old GOL serves until the new one is ready.
    assert_eq!(setup.served_gol(), Some(old.clone()));
    assert_eq!(lifecycle.poll(), Poll::Built);
    assert_eq!(env.builds(), 2);
    assert_ne!(setup.served_gol(), Some(old));
    assert_eq!(
        State::load(&setup.config.data_dir)
            .unwrap()
            .unwrap()
            .fingerprint,
        builder::fingerprint()
    );
}

#[test]
fn disk_preflight_refuses_before_spawn() {
    let setup = Setup::new();
    let env = MockEnv::new();
    // "version 1" is 9 bytes; a build needs 22.
    env.free.store(21, Ordering::SeqCst);
    let mut lifecycle = setup.lifecycle(env.clone());
    lifecycle.start();
    let Poll::Failed(message) = lifecycle.poll() else {
        panic!("the build was not refused");
    };
    assert!(message.contains("not enough disk space"), "{message}");
    assert_eq!(env.builds(), 0);
    assert!(setup.handle.current().is_none());
    assert_eq!(setup.progress.get(), BuildState::Failed(message));
}

#[test]
fn failed_build_keeps_old_and_backs_off() {
    let setup = Setup::new();
    let env = MockEnv::new();
    let mut lifecycle = setup.serving(&env);
    let gol = setup.served_gol().unwrap();

    env.fail.store(true, Ordering::SeqCst);
    setup.replace_source(b"version 2");
    assert_eq!(lifecycle.poll(), Poll::Pending);
    assert!(matches!(lifecycle.poll(), Poll::Failed(_)));
    assert_eq!(env.builds(), 2);
    assert_eq!(setup.served_gol(), Some(gol.clone()));
    assert!(matches!(setup.progress.get(), BuildState::Failed(_)));
    assert_eq!(
        std::fs::read_dir(&setup.config.data_dir).unwrap().count(),
        3,
        "only the old GOL and both manifests remain"
    );

    // 5 minutes, then 10.
    assert_eq!(lifecycle.poll(), Poll::BackingOff);
    env.advance(Duration::from_secs(5 * 60));
    assert!(matches!(lifecycle.poll(), Poll::Failed(_)));
    assert_eq!(env.builds(), 3);
    env.advance(Duration::from_secs(5 * 60));
    assert_eq!(lifecycle.poll(), Poll::BackingOff);
    env.advance(Duration::from_secs(5 * 60));
    env.fail.store(false, Ordering::SeqCst);
    assert_eq!(lifecycle.poll(), Poll::Built);
    assert_eq!(setup.progress.get(), BuildState::Idle);
    assert_ne!(setup.served_gol(), Some(gol));
}

#[test]
fn swap_keeps_inflight_queries_after_unlink() {
    let setup = Setup::new();
    let env = MockEnv::new();
    let mut lifecycle = setup.serving(&env);
    let old = setup.handle.current().unwrap();
    let old_path = setup.gol_path(&old.gol);

    setup.replace_source(b"version 2");
    assert_eq!(lifecycle.poll(), Poll::Pending);
    assert_eq!(lifecycle.poll(), Poll::Built);
    assert!(old_path.exists());
    setup.replace_source(b"version 3");
    assert_eq!(lifecycle.poll(), Poll::Pending);
    assert_eq!(lifecycle.poll(), Poll::Built);
    assert!(!old_path.exists(), "the superseded GOL was not unlinked");
    assert_ne!(setup.served_gol().unwrap(), old.gol);

    assert!(query(&old) > 0);
}

#[tokio::test]
async fn http_no_5xx_across_swap() {
    let setup = Setup::new();
    let env = MockEnv::new();
    drop(setup.serving(&env));
    let first = setup.served_gol().unwrap();
    let router = regol_server::router(
        Interpreter::new(
            Arc::clone(&setup.handle),
            Limits::from_config(&setup.config),
        ),
        Arc::clone(&setup.progress),
    );
    let (started, building) = tokio::sync::oneshot::channel();
    let (resume, paused) = std::sync::mpsc::channel();
    let mut lifecycle = setup.lifecycle(Swapping {
        gate: Mutex::new(Some((started, paused))),
    });
    lifecycle.start();
    setup.replace_source(b"version 2");
    assert_eq!(lifecycle.poll(), Poll::Pending);
    let swap = tokio::task::spawn_blocking(move || lifecycle.poll());
    let bound = Duration::from_secs(15);
    tokio::time::timeout(bound, building)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(setup.progress.get(), BuildState::Building);
    let read = || async {
        let (status, _, bytes) =
            tokio::time::timeout(bound, common::send(&router, common::post_form(QUERY)))
                .await
                .unwrap();
        assert_eq!(status, StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(body.get("remark").is_none());
        body["elements"][0]["id"].as_u64().unwrap()
    };
    assert_eq!(read().await, 274813698);
    resume.send(()).unwrap();
    assert_eq!(
        tokio::time::timeout(bound, swap).await.unwrap().unwrap(),
        Poll::Built
    );
    assert_ne!(setup.served_gol().unwrap(), first);
    assert_eq!(read().await, 1);
}

type SwapGate = (
    tokio::sync::oneshot::Sender<()>,
    std::sync::mpsc::Receiver<()>,
);
struct Swapping {
    gate: Mutex<Option<SwapGate>>,
}

impl Env for Swapping {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
    fn free_space(&self, _: &Path) -> std::io::Result<u64> {
        Ok(u64::MAX)
    }
    fn build(&self, job: Build<'_>) -> Result<(), String> {
        let (started, paused) = self.gate.lock().unwrap().take().unwrap();
        started.send(()).unwrap();
        paused.recv_timeout(Duration::from_secs(15)).unwrap();
        fs::copy(common::edges_path(), job.out()).unwrap();
        Ok(())
    }
}

#[test]
fn state_file_is_camel_case() {
    let setup = Setup::new();
    let env = MockEnv::new();
    drop(setup.serving(&env));
    let text = std::fs::read_to_string(setup.config.data_dir.join(STATE_FILE)).unwrap();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    for key in ["gol", "source", "fingerprint", "builtAt"] {
        assert!(value.get(key).is_some(), "{key} in {text}");
    }
    for key in ["dev", "ino", "size", "mtimeNs", "replicationTimestamp"] {
        assert!(value["source"].get(key).is_some(), "{key} in {text}");
    }
}

#[test]
fn panicking_build_backs_off() {
    let setup = Setup::new();
    let env = MockEnv::new();
    let mut lifecycle = setup.serving(&env);
    let gol = setup.served_gol().unwrap();

    env.panic.store(true, Ordering::SeqCst);
    setup.replace_source(b"version 2");
    assert_eq!(lifecycle.poll(), Poll::Pending);
    let Poll::Failed(message) = lifecycle.poll() else {
        panic!("the panic was not a failed build");
    };
    assert!(message.contains("mock build panic"), "{message}");
    assert_eq!(setup.progress.get(), BuildState::Failed(message));
    assert_eq!(setup.served_gol(), Some(gol));
    assert_eq!(lifecycle.poll(), Poll::BackingOff);

    env.panic.store(false, Ordering::SeqCst);
    env.advance(Duration::from_secs(5 * 60));
    assert_eq!(lifecycle.poll(), Poll::Built);
    assert_eq!(env.builds(), 3);
}

#[test]
fn backoff_survives_a_restart() {
    let setup = Setup::new();
    let env = MockEnv::new();
    let mut lifecycle = setup.serving(&env);
    env.fail.store(true, Ordering::SeqCst);
    setup.replace_source(b"version 2");
    assert_eq!(lifecycle.poll(), Poll::Pending);
    assert!(matches!(lifecycle.poll(), Poll::Failed(_)));
    let recorded = Recorded::load(&setup.config.data_dir).unwrap();
    let backoff = recorded.backoff.expect("the backoff in state.json");
    assert_eq!(backoff.failures, 1);
    assert_eq!(backoff.message, "mock build failure");
    assert!(
        recorded.serving.is_some(),
        "the GOL in service stays recorded"
    );
    drop(lifecycle);

    // As after an OOM kill: the restarted server serves the old GOL and waits.
    let restarted = Setup {
        handle: Arc::new(LibraryHandle::default()),
        progress: Arc::new(Progress::default()),
        ..setup
    };
    let mut lifecycle = restarted.lifecycle(env.clone());
    lifecycle.start();
    assert!(restarted.served_gol().is_some());
    assert!(matches!(restarted.progress.get(), BuildState::Failed(_)));
    assert_eq!(lifecycle.poll(), Poll::BackingOff);
    assert_eq!(env.builds(), 2);

    // The retry of the same source needs no second stable poll, and counts on.
    env.advance(Duration::from_secs(5 * 60));
    assert!(matches!(lifecycle.poll(), Poll::Failed(_)));
    assert_eq!(env.builds(), 3);
    let backoff = Recorded::load(&restarted.config.data_dir)
        .unwrap()
        .backoff
        .unwrap();
    assert_eq!(backoff.failures, 2);

    env.fail.store(false, Ordering::SeqCst);
    env.advance(Duration::from_secs(10 * 60));
    assert_eq!(lifecycle.poll(), Poll::Built);
    assert_eq!(
        Recorded::load(&restarted.config.data_dir).unwrap().backoff,
        None
    );
}

/// Serve a GOL, then fail to build a changed source once: a backoff in `state.json`.
fn failed_once(setup: &Setup, env: &MockEnv) {
    let mut lifecycle = setup.serving(env);
    env.fail.store(true, Ordering::SeqCst);
    setup.replace_source(b"version 2");
    assert_eq!(lifecycle.poll(), Poll::Pending);
    assert!(matches!(lifecycle.poll(), Poll::Failed(_)));
    assert!(
        Recorded::load(&setup.config.data_dir)
            .unwrap()
            .backoff
            .is_some()
    );
    env.fail.store(false, Ordering::SeqCst);
}

#[test]
fn different_build_memory_resets_the_backoff() {
    let setup = Setup::new();
    let env = MockEnv::new();
    failed_once(&setup, &env);
    let backoff = Recorded::load(&setup.config.data_dir)
        .unwrap()
        .backoff
        .unwrap();
    assert_eq!(backoff.build_memory_mib, Some(1024));

    // The operator raises the memory after an OOM kill and restarts.
    let restarted = Setup {
        config: Config {
            build_memory_mib: 2048,
            ..setup.config.clone()
        },
        handle: Arc::new(LibraryHandle::default()),
        progress: Arc::new(Progress::default()),
        ..setup
    };
    let mut lifecycle = restarted.lifecycle(env.clone());
    lifecycle.start();
    assert_eq!(restarted.progress.get(), BuildState::Idle);
    assert_eq!(lifecycle.poll(), Poll::Pending);
    assert_eq!(lifecycle.poll(), Poll::Built);
    assert_eq!(env.builds(), 3);
}

#[test]
fn different_fingerprint_resets_the_backoff() {
    let setup = Setup::new();
    let env = MockEnv::new();
    failed_once(&setup, &env);
    let mut recorded = Recorded::load(&setup.config.data_dir).unwrap();
    recorded.backoff.as_mut().unwrap().fingerprint = "regol-server 0.0.0; regol 0.0.0".into();
    recorded.store(&setup.config.data_dir).unwrap();

    let restarted = Setup {
        handle: Arc::new(LibraryHandle::default()),
        progress: Arc::new(Progress::default()),
        ..setup
    };
    let mut lifecycle = restarted.lifecycle(env.clone());
    lifecycle.start();
    assert_eq!(restarted.progress.get(), BuildState::Idle);
    assert_eq!(lifecycle.poll(), Poll::Pending);
    assert_eq!(lifecycle.poll(), Poll::Built);
    assert_eq!(env.builds(), 3);
}

#[test]
fn corrected_source_resets_the_backoff() {
    let setup = Setup::new();
    let env = MockEnv::new();
    let mut lifecycle = setup.serving(&env);
    env.fail.store(true, Ordering::SeqCst);
    setup.replace_source(b"broken");
    assert_eq!(lifecycle.poll(), Poll::Pending);
    assert!(matches!(lifecycle.poll(), Poll::Failed(_)));
    assert_eq!(lifecycle.poll(), Poll::BackingOff);

    // A fixed file replaces the broken one: no waiting out the backoff,
    // but the usual second stable poll.
    env.fail.store(false, Ordering::SeqCst);
    setup.replace_source(b"fixed");
    assert_eq!(lifecycle.poll(), Poll::Pending);
    assert_eq!(lifecycle.poll(), Poll::Built);
}

#[test]
fn reverting_to_the_served_source_clears_the_failure() {
    let setup = Setup::new();
    let env = MockEnv::new();
    let mut lifecycle = setup.serving(&env);
    let served = setup.config.osm_source.with_extension("served");
    std::fs::hard_link(&setup.config.osm_source, &served).unwrap();
    env.fail.store(true, Ordering::SeqCst);
    setup.replace_source(b"broken");
    assert_eq!(lifecycle.poll(), Poll::Pending);
    assert!(matches!(lifecycle.poll(), Poll::Failed(_)));
    assert_eq!(lifecycle.poll(), Poll::BackingOff);

    // The operator puts the served file back: its inode, size and mtime.
    std::fs::rename(&served, &setup.config.osm_source).unwrap();
    assert_eq!(lifecycle.poll(), Poll::Unchanged);
    assert_eq!(setup.progress.get(), BuildState::Idle);
    let recorded = Recorded::load(&setup.config.data_dir).unwrap();
    assert_eq!(recorded.backoff, None);
    assert_eq!(recorded.serving.map(|state| state.gol), setup.served_gol());
    drop(lifecycle);

    // And it stays cleared across a restart.
    let restarted = Setup {
        handle: Arc::new(LibraryHandle::default()),
        progress: Arc::new(Progress::default()),
        ..setup
    };
    let mut lifecycle = restarted.lifecycle(env.clone());
    lifecycle.start();
    assert_eq!(restarted.progress.get(), BuildState::Idle);
    assert_eq!(lifecycle.poll(), Poll::Unchanged);
    assert_eq!(env.builds(), 2);
}

#[test]
fn recorded_gol_must_be_a_file_name() {
    let setup = Setup::new();
    let env = MockEnv::new();
    drop(setup.serving(&env));
    // A GOL outside the data directory.
    let outside = setup.config.data_dir.with_file_name("outside.gol");
    std::fs::copy(common::fixture_path(), &outside).unwrap();
    let mut state = State::load(&setup.config.data_dir).unwrap().unwrap();
    fs::remove_file(setup.gol_path("state.previous.json")).unwrap();
    state.gol = "../outside.gol".into();
    state.store(&setup.config.data_dir).unwrap();

    let restarted = Setup {
        handle: Arc::new(LibraryHandle::default()),
        progress: Arc::new(Progress::default()),
        ..setup
    };
    let mut lifecycle = restarted.lifecycle(env.clone());
    lifecycle.start();
    assert_eq!(restarted.served_gol(), None);
    assert!(outside.exists());
}

#[test]
fn damaged_manifest_recovers_prior_while_source_missing() {
    let setup = Setup::new();
    let env = MockEnv::new();
    let mut lifecycle = setup.serving(&env);
    let first = setup.served_gol().unwrap();
    setup.replace_source(b"second");
    assert_eq!(lifecycle.poll(), Poll::Pending);
    assert_eq!(lifecycle.poll(), Poll::Built);
    let second = setup.served_gol().unwrap();
    drop(lifecycle);
    setup.handle.clear();
    fs::write(setup.gol_path(STATE_FILE), b"{").unwrap();
    fs::remove_file(&setup.config.osm_source).unwrap();
    let mut restarted = setup.lifecycle(env.clone());
    restarted.start();
    assert_eq!(restarted.poll(), Poll::SourceMissing);
    assert_eq!(setup.served_gol(), Some(first));
    assert!(query(&setup.handle.current().unwrap()) > 0);
    setup.replace_source(b"replacement");
    env.fail.store(true, Ordering::SeqCst);
    assert_eq!(restarted.poll(), Poll::Pending);
    assert!(matches!(restarted.poll(), Poll::Failed(_)));
    assert!(setup.gol_path(&second).is_file());
}

#[test]
fn ambiguous_state_and_open_errors_preserve_files() {
    let setup = Setup::new();
    let env = MockEnv::new();
    drop(setup.serving(&env));
    setup.handle.clear();
    let gol = setup.gol_path(&State::load(&setup.config.data_dir).unwrap().unwrap().gol);
    let state = setup.gol_path(STATE_FILE);
    fs::remove_file(setup.gol_path("state.previous.json")).unwrap();
    let original = fs::read(&state).unwrap();
    fs::write(&state, b"{").unwrap();
    let mut recovery = setup.lifecycle(env.clone());
    recovery.start();
    assert!(matches!(recovery.poll(), Poll::Failed(_)));
    assert_eq!(fs::read(&state).unwrap(), b"{");
    assert!(gol.exists());
    drop(recovery);
    fs::write(&state, original).unwrap();
    let saved = setup.gol_path("osm-20260101T000000Z.gol");
    fs::rename(&gol, &saved).unwrap();
    fs::write(&gol, b"cannot open").unwrap();
    let mut recovery = setup.lifecycle(env.clone());
    recovery.start();
    assert!(matches!(recovery.poll(), Poll::Failed(_)));
    assert!(saved.exists() && gol.exists());
    assert_eq!(env.builds(), 1);
}

#[test]
fn safe_state_writes_and_no_symlink_reads() {
    use std::os::unix::fs::symlink;
    let setup = Setup::new();
    let env = MockEnv::new();
    let mut life = setup.serving(&env);
    let gol = setup.gol_path(&setup.served_gol().unwrap());
    let other = setup.gol_path(".tmp-unrelated");
    fs::write(&other, b"preserve").unwrap();
    symlink(&other, setup.gol_path("state.json.tmp")).unwrap();
    let unknown = setup.gol_path("osm-20201201T000000Z.gol");
    fs::copy(common::edges_path(), &unknown).unwrap();
    setup.replace_source(b"changed");
    assert_eq!(life.poll(), Poll::Pending);
    assert_eq!(life.poll(), Poll::Built);
    assert_eq!(fs::read(&other).unwrap(), b"preserve");
    assert!(unknown.exists());
    drop(life);
    fs::remove_file(&gol).unwrap();
    symlink(&unknown, &gol).unwrap();
    assert!(regol_server::library::open_gol(&gol).is_err());
    let state = setup.gol_path(STATE_FILE);
    fs::remove_file(&state).unwrap();
    symlink(setup.gol_path("state.previous.json"), &state).unwrap();
    assert!(Recorded::load(&setup.config.data_dir).is_err());
}

#[test]
fn exclusive_directory_lock_and_bind_first() {
    let setup = Setup::new();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_regol-server"))
        .env("REGOL_LISTEN", listener.local_addr().unwrap().to_string())
        .env("REGOL_DATA_DIR", &setup.config.data_dir)
        .arg("serve")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!setup.config.data_dir.exists());
    let env = MockEnv::new();
    let first = setup.serving(&env);
    let second = || {
        Lifecycle::new(
            setup.config.clone(),
            Arc::default(),
            Arc::default(),
            env.clone(),
        )
    };
    assert!(second().is_err());
    drop(first);
    assert!(second().is_ok());
}

struct Relink {
    source: PathBuf,
    before_open: bool,
}

impl Relink {
    fn replace(&self) {
        fs::rename(&self.source, self.source.with_extension("saved")).unwrap();
        fs::copy(common::fixture_pbf(), &self.source).unwrap();
    }
}

impl Env for Relink {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
    fn free_space(&self, _: &Path) -> std::io::Result<u64> {
        if self.before_open {
            self.replace();
        }
        Ok(u64::MAX)
    }
    fn build(&self, job: Build<'_>) -> Result<(), String> {
        assert!(!self.before_open, "must reject a different opened inode");
        self.replace();
        let result = SystemEnv {
            exe: env!("CARGO_BIN_EXE_regol-server").into(),
        }
        .build(job);
        fs::rename(self.source.with_extension("saved"), &self.source).unwrap();
        result
    }
}

#[test]
fn child_reads_polled_inode_across_relink() {
    for before_open in [false, true] {
        let setup = Setup::new();
        fs::copy(common::edges_pbf(), &setup.config.osm_source).unwrap();
        let mut life = setup.lifecycle(Relink {
            source: setup.config.osm_source.clone(),
            before_open,
        });
        life.start();
        if before_open {
            assert!(
                matches!(life.poll(), Poll::Failed(e) if e.contains("changed between poll and open"))
            );
            assert!(setup.handle.current().is_none());
        } else {
            assert_eq!(life.poll(), Poll::Built);
            assert_eq!(life.poll(), Poll::Unchanged);
            assert_eq!(query(&setup.handle.current().unwrap()), 1);
        }
    }
}

#[test]
fn watchdog_reaps_child_and_persists_attempt() {
    use std::os::unix::fs::PermissionsExt;
    let mut setup = Setup::new();
    setup.config.build_timeout_seconds = 1;
    let exe = setup.config.osm_source.with_extension("sh");
    // Capture what was already durable before the child started. exec keeps its PID.
    fs::write(
        &exe,
        r#"#!/bin/sh
dir=$(dirname "$0")/../data
stage=$(dirname "$3")
echo "$stage" > "$dir/stage"
stat -c %a "$stage" > "$dir/mode"
mkdir "$stage/.regol-spill-test"
echo partial > "$stage/.regol-spill-test/bytes"
echo partial > "$3"
echo partial > "$stage/.temporary-output"
echo $$ > "$dir/pid"
cp "$dir/state.json" "$dir/attempt"
for fd in /proc/$$/fd/*; do
    if [ "$fd" -ef "$dir" ]; then touch "$dir/inherited"; fi
done
exec sleep 8
"#,
    )
    .unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    let mut life = setup.lifecycle(SystemEnv { exe });
    life.start();
    let Poll::Failed(error) = life.poll() else {
        panic!("watchdog did not stop the child")
    };
    assert!(error.contains("timed out"), "{error}");
    assert!(
        setup.gol_path("inherited").exists(),
        "child lost the lock at exec"
    );
    let mode = fs::read_to_string(setup.gol_path("mode")).unwrap();
    assert_eq!(mode.trim(), "700");
    let stage = fs::read_to_string(setup.gol_path("stage")).unwrap();
    let stage = Path::new(stage.trim());
    assert_eq!(stage.parent(), Some(setup.config.data_dir.as_path()));
    assert!(!stage.exists(), "leaked interrupted build files");
    let pid = fs::read_to_string(setup.gol_path("pid")).unwrap();
    assert!(!Path::new("/proc").join(pid.trim()).exists());
    let attempt: serde_json::Value =
        serde_json::from_slice(&fs::read(setup.gol_path("attempt")).unwrap()).unwrap();
    assert_eq!(attempt["backoff"]["failures"], 1);
    assert_eq!(
        Recorded::load(&setup.config.data_dir)
            .unwrap()
            .backoff
            .unwrap()
            .message,
        error
    );
    drop(life);
    let mut restart = setup.lifecycle(MockEnv::new());
    restart.start();
    assert_eq!(restart.poll(), Poll::BackingOff);
}

#[test]
fn shutdown_during_gol_sync_keeps_the_serving_generation() {
    let setup = Setup::new();
    let env = MockEnv::new();
    let mut lifecycle = setup.serving(&env);
    let current = setup.served_gol().unwrap();
    setup.replace_source(b"B");
    lifecycle.poll();
    env.stop_on_sync.set(lifecycle.stop_flag()).unwrap();
    let result = lifecycle.poll();
    let recorded = State::load(&setup.config.data_dir).unwrap().unwrap();
    assert_eq!(
        (result, setup.served_gol(), recorded.gol),
        (
            Poll::Failed("build interrupted by shutdown".into()),
            Some(current.clone()),
            current
        )
    );
}

#[test]
fn failed_manifest_publication_preserves_all_snapshots() {
    let setup = Setup::new();
    let env = MockEnv::new();
    let mut lifecycle = setup.serving(&env);
    setup.replace_source(b"B");
    assert_eq!(lifecycle.poll(), Poll::Pending);
    assert_eq!(lifecycle.poll(), Poll::Built);
    let current = setup.served_gol().unwrap();
    env.block_publication.store(true, Ordering::SeqCst);
    setup.replace_source(b"C");
    assert_eq!(lifecycle.poll(), Poll::Pending);
    assert!(
        matches!(lifecycle.poll(), Poll::Failed(message) if message.contains("cannot write state.json"))
    );
    assert_eq!(setup.served_gol().unwrap(), current);
    let snapshots = fs::read_dir(&setup.config.data_dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "gol"))
        .count();
    assert_eq!(snapshots, 3);
    drop(lifecycle);
    setup.handle.clear();
    let mut restart = setup.lifecycle(env);
    restart.start();
    assert_eq!(setup.served_gol().unwrap(), current);
}

fn wait_until(mut condition: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(std::time::Instant::now() < deadline, "condition timed out");
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct Process(std::process::Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn sigterm_before_http_startup_interrupts_the_first_build() {
    use rustix::{
        io::{ioctl_fionbio, ioctl_fionread},
        process::{Pid, Signal, kill_process},
    };
    use std::{io, io::Read, process::Command};
    const INTERRUPTED: &str = "build interrupted by shutdown";

    // A full stderr pipe holds the main thread at the "serving" log before
    // its first HTTP poll. The worker can still record the first build.
    let (mut logs, mut stderr) = io::pipe().unwrap();
    ioctl_fionbio(&stderr, true).unwrap();
    let full = io::copy(&mut io::repeat(0), &mut stderr).unwrap_err();
    assert_eq!(full.kind(), io::ErrorKind::WouldBlock);
    ioctl_fionbio(&stderr, false).unwrap();
    let padding = ioctl_fionread(&logs).unwrap() as usize;

    let setup = Setup::new();
    let mut server = Process(
        Command::new(env!("CARGO_BIN_EXE_regol-server"))
            .arg("serve")
            .env("REGOL_LISTEN", setup.config.listen.to_string())
            .env("REGOL_DATA_DIR", &setup.config.data_dir)
            .env("REGOL_OSM_SOURCE", common::fixture_pbf())
            .env("RUST_LOG", "info")
            .stderr(stderr)
            .spawn()
            .unwrap(),
    );
    wait_until(|| setup.gol_path(STATE_FILE).is_file());
    let lock = File::open(&setup.config.data_dir).unwrap();
    assert!(lock.try_lock().is_err());
    kill_process(Pid::from_child(&server.0), Signal::TERM).unwrap();
    // The worker persists the interruption before logging it. Keep stderr
    // full until then so the main thread cannot help process the signal.
    wait_until(|| {
        Recorded::load(&setup.config.data_dir)
            .unwrap()
            .backoff
            .is_some_and(|backoff| backoff.message == INTERRUPTED)
    });
    logs.read_exact(&mut vec![0; padding]).unwrap();
    wait_until(|| server.0.try_wait().unwrap().is_some());
    let status = server.0.wait().unwrap();
    assert!(status.success(), "server exited with {status}");

    lock.try_lock().unwrap();
    let recorded = Recorded::load(&setup.config.data_dir).unwrap();
    assert!(recorded.serving.is_none());
    assert_eq!(recorded.backoff.unwrap().message, INTERRUPTED);
    // Only the durable backoff remains, with no staging files or generation.
    assert_eq!(fs::read_dir(&setup.config.data_dir).unwrap().count(), 1);
}

#[test]
fn shutdown_stops_polling_before_draining_an_unread_response() {
    use std::{
        io::{BufRead, BufReader, Write},
        net::{TcpListener, TcpStream},
        process::Command,
    };
    let setup = Setup::new();
    drop(setup.serving(&MockEnv::new()));
    let state = setup.gol_path(STATE_FILE);
    let before = fs::read(&state).unwrap();
    let log = setup.gol_path("server.log");
    let addr = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let mut server = Process(
        Command::new(env!("CARGO_BIN_EXE_regol-server"))
            .env("REGOL_LISTEN", addr.to_string())
            .env("REGOL_DATA_DIR", &setup.config.data_dir)
            .env("REGOL_OSM_SOURCE", &setup.config.osm_source)
            .env("REGOL_SOURCE_POLL_SECONDS", "1")
            .env("RUST_LOG", "info")
            .stderr(File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    let logged = |message: &str| fs::read_to_string(&log).unwrap().contains(message);
    wait_until(|| logged("serving the recorded GOL"));
    let mut client = TcpStream::connect(addr).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let ql = "[out:json];way(51.16,6.60,51.24,6.80);out geom 50000;";
    write!(
        client,
        "POST /api/interpreter HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{ql}",
        ql.len()
    )
    .unwrap();
    let mut reader = BufReader::new(client);
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        assert_ne!(reader.read_line(&mut headers).unwrap(), 0);
    }
    assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
    let size: usize = headers
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .unwrap()
        .parse()
        .unwrap();
    assert!(size > 8_000_000, "{size}");
    let signalled = std::time::Instant::now();
    assert!(
        Command::new("kill")
            .args(["-TERM", &server.0.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    wait_until(|| logged("shutting down"));
    setup.replace_source(&fs::read(common::edges_pbf()).unwrap());
    // Keep the body unread through two one-second polls and the drain deadline.
    wait_until(|| {
        assert_eq!(
            fs::read(&state).unwrap(),
            before,
            "started a build during shutdown"
        );
        server.0.try_wait().unwrap().is_some()
    });
    assert!(server.0.wait().unwrap().success());
    let elapsed = signalled.elapsed();
    assert!(
        elapsed <= Duration::from_millis(4500),
        "shutdown took {elapsed:?}"
    );
    assert!(logged("HTTP drain timed out"));
    assert!(!logged("built GOL") && !logged("new GOL in service"));
    drop(reader);
}

#[cfg(target_os = "linux")]
#[test]
fn parent_death_releases_the_inherited_build_lock() {
    use std::{os::unix::fs::PermissionsExt, process::Command};
    const ROOT: &str = "REGOL_TEST_BUILD_PARENT";
    if let Some(root) = std::env::var_os(ROOT) {
        let mut config = Config::from_env().unwrap();
        config.data_dir = PathBuf::from(root);
        config.osm_source = common::edges_pbf();
        let exe = config.data_dir.join("stall.sh");
        let mut life =
            Lifecycle::new(config, Arc::default(), Arc::default(), SystemEnv { exe }).unwrap();
        life.poll();
        panic!("stalled build ended unexpectedly");
    }

    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("stall.sh");
    fs::write(
        &exe,
        "#!/bin/sh\necho $$ > \"$REGOL_TEST_BUILD_PARENT/pid\"\nexec sleep 30\n",
    )
    .unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    let mut parent = Process(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "parent_death_releases_the_inherited_build_lock"])
            .env(ROOT, dir.path())
            .spawn()
            .unwrap(),
    );
    let pid = dir.path().join("pid");
    wait_until(|| fs::read_to_string(&pid).is_ok_and(|s| !s.trim().is_empty()));
    let proc = Path::new("/proc").join(fs::read_to_string(pid).unwrap().trim());
    wait_until(|| fs::read_to_string(proc.join("comm")).is_ok_and(|s| s.trim() == "sleep"));
    let lock = File::open(dir.path()).unwrap();
    assert!(lock.try_lock().is_err());
    let inherited = fs::read_dir(proc.join("fd"))
        .unwrap()
        .flatten()
        .any(|fd| fs::read_link(fd.path()).is_ok_and(|path| path == dir.path()));
    parent.0.kill().unwrap();
    parent.0.wait().unwrap();
    assert!(inherited, "exec lost the data directory descriptor");
    wait_until(|| lock.try_lock().is_ok());
}

#[test]
fn missing_spatial_entry_prevents_publication() {
    use regol_server::library::open_gol;
    let setup = Setup::new();
    let broken = setup._dir.path().join("broken.gol");
    // In edges.gol the single node leaf follows its 20-byte R-tree entry
    // (relative pointer with leaf and last flags, then four coordinates).
    // Move only the index box to (0,0), leaving the record intact.
    let original = open_gol(common::edges_path()).unwrap();
    let node = original.features().next().unwrap().unwrap();
    assert_eq!(node.id().to_string(), "N1");
    let point = node.bounds().unwrap().min;
    let entry = [20 | 3, point.x, point.y, point.x, point.y]
        .map(i32::to_le_bytes)
        .concat();
    let mut bytes = fs::read(common::edges_path()).unwrap();
    let offset = bytes.windows(entry.len()).position(|v| v == entry).unwrap();
    bytes[offset + 4..offset + 20].fill(0);
    fs::write(&broken, bytes).unwrap();
    let damaged = open_gol(&broken).unwrap();
    let feature = damaged.features().next().unwrap().unwrap();
    assert_eq!(feature.id(), node.id());
    assert_eq!(feature.bounds().unwrap(), node.bounds().unwrap());
    assert!(
        damaged
            .feature_set()
            .in_bounds(feature.bounds().unwrap())
            .get(feature.id())
            .unwrap()
            .is_none()
    );

    let mut life = setup.lifecycle(MockEnv {
        fixture: Some(broken),
        ..MockEnv::new()
    });
    life.start();
    assert!(matches!(life.poll(), Poll::Failed(e) if e.contains("missing smoke feature N1")));
    assert!(setup.handle.current().is_none());
    assert!(State::load(&setup.config.data_dir).unwrap().is_none());
    assert!(!setup.gol_path("state.previous.json").exists());
}

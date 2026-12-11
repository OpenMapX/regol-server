mod common;

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

use axum::http::StatusCode;
use regol_server::{
    builder::{self, Env, SystemEnv},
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

    fn build(&self, _: &Path, out: &Path, _: u64) -> Result<(), String> {
        self.builds.fetch_add(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst) {
            return Err("mock build failure".into());
        }
        if self.panic.load(Ordering::SeqCst) {
            panic!("mock build panic");
        }
        std::fs::copy(common::fixture_path(), out)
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
        builder::replication_timestamp(&setup.config.osm_source).unwrap(),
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
    assert!(!setup.gol_path(&first).exists());
    assert_eq!(lifecycle.poll(), Poll::Unchanged);

    // A source that changes again between polls waits for a stable one.
    setup.replace_source(b"version 3");
    assert_eq!(lifecycle.poll(), Poll::Pending);
    setup.replace_source(b"version 4");
    assert_eq!(lifecycle.poll(), Poll::Pending);
    assert_eq!(lifecycle.poll(), Poll::Built);
    assert_eq!(env.builds(), 3);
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
        2,
        "only the old GOL and state.json remain"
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
    assert!(!old_path.exists(), "the superseded GOL was not unlinked");
    assert_ne!(setup.served_gol().unwrap(), old.gol);

    assert!(query(&old) > 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_no_5xx_across_swap() {
    let setup = Setup::new();
    let env = MockEnv::new();
    let lifecycle = setup.serving(&env);
    let first = setup.served_gol().unwrap();
    let router = regol_server::router(
        Interpreter::new(
            Arc::clone(&setup.handle),
            Limits {
                max_timeout: Duration::from_secs(60),
                queue_wait: Duration::from_secs(15),
                slots: 2,
            },
        ),
        Arc::clone(&setup.progress),
    );

    let done = Arc::new(AtomicBool::new(false));
    let client = {
        let done = Arc::clone(&done);
        tokio::spawn(async move {
            let mut statuses = Vec::new();
            while !done.load(Ordering::SeqCst) || statuses.len() < 20 {
                statuses.push(send_status(&router).await);
            }
            statuses
        })
    };
    let rebuilds = {
        let source = setup.config.osm_source.clone();
        tokio::task::spawn_blocking(move || {
            let mut lifecycle = lifecycle;
            for version in 2..5 {
                let temporary = source.with_extension("new");
                std::fs::write(&temporary, format!("version {version}")).unwrap();
                std::fs::rename(&temporary, &source).unwrap();
                assert_eq!(lifecycle.poll(), Poll::Pending);
                assert_eq!(lifecycle.poll(), Poll::Built);
            }
        })
    };
    rebuilds.await.unwrap();
    done.store(true, Ordering::SeqCst);
    let statuses = client.await.unwrap();

    assert_eq!(env.builds(), 4);
    assert_ne!(setup.served_gol().unwrap(), first);
    assert!(
        statuses.iter().all(|status| *status == StatusCode::OK),
        "{statuses:?}"
    );
}

async fn send_status(router: &axum::Router) -> StatusCode {
    common::send(router, common::post_form(QUERY)).await.0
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

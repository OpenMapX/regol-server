mod common;

use std::{process::Command, sync::Arc, time::Duration};

use axum::{Router, http::StatusCode};
use common::{get, send};
use regol_server::{
    interpreter::{Interpreter, Limits},
    library::{BuildState, LibraryHandle, Progress},
};

fn app(ready: bool, build: BuildState) -> Router {
    let handle = Arc::new(LibraryHandle::default());
    if ready {
        handle.swap(common::served(common::fixture()));
    }
    let progress = Arc::new(Progress::default());
    progress.set(build);
    let limits = Limits {
        max_timeout: Duration::from_secs(180),
        queue_wait: Duration::from_secs(15),
        slots: 2,
    };
    regol_server::router(Interpreter::new(handle, limits), progress)
}

async fn fetch(router: &Router, uri: &str) -> (StatusCode, String) {
    let (status, _, body) = send(router, get(uri)).await;
    (status, String::from_utf8(body).unwrap())
}

#[tokio::test]
async fn status_ready_text() {
    let router = app(true, BuildState::Idle);
    let (status, text) = fetch(&router, "/api/status").await;
    assert_eq!(status, StatusCode::OK);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 7, "{text}");
    assert_eq!(lines[0], "Connected as: 0");
    let time = lines[1].strip_prefix("Current time: ").unwrap();
    assert!(
        time::OffsetDateTime::parse(time, &time::format_description::well_known::Rfc3339).is_ok(),
        "{time}"
    );
    assert_eq!(
        lines[2..],
        [
            "Rate limit: 0",
            "2 slots available now.",
            "regol: data 2026-12-11T00:00:00Z",
            "regol: gol fixture.gol",
            "regol: build idle",
        ]
    );
    assert_eq!(fetch(&router, "/healthz").await.0, StatusCode::OK);

    let failed = app(true, BuildState::Failed("not enough disk space".into()));
    assert!(
        fetch(&failed, "/api/status")
            .await
            .1
            .contains("regol: build failed: not enough disk space\n")
    );
}

#[tokio::test]
async fn status_503_when_building_first() {
    let router = app(false, BuildState::Building);
    let (status, text) = fetch(&router, "/api/status").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(text.contains("2 slots available now.\n"), "{text}");
    assert!(text.contains("regol: data none\nregol: gol none\nregol: build building\n"));
    assert_eq!(
        fetch(&router, "/healthz").await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
}

/// Serve the app on an ephemeral port and run `regol-server healthcheck` against it.
fn healthcheck(router: Option<Router>) -> bool {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let address = listener.local_addr().unwrap();
    match router {
        Some(router) => {
            runtime.spawn(async move { axum::serve(listener, router).await });
        }
        // Nothing listens on the port.
        None => drop(listener),
    }
    Command::new(env!("CARGO_BIN_EXE_regol-server"))
        .arg("healthcheck")
        .env_clear()
        .env("REGOL_LISTEN", address.to_string())
        .status()
        .unwrap()
        .success()
}

#[test]
fn healthcheck_exit_codes() {
    assert!(healthcheck(Some(app(true, BuildState::Idle))));
    assert!(!healthcheck(Some(app(false, BuildState::Building))));
    assert!(!healthcheck(None));
}

#[tokio::test]
async fn status_names_an_mtime_data_age() {
    let handle = Arc::new(LibraryHandle::default());
    handle.swap(regol_server::library::Served {
        timestamp_from_mtime: true,
        ..common::served(common::fixture())
    });
    let limits = Limits {
        max_timeout: Duration::from_secs(180),
        queue_wait: Duration::from_secs(15),
        slots: 2,
    };
    let router = regol_server::router(
        Interpreter::new(handle, limits),
        Arc::new(Progress::default()),
    );
    let (_, text) = fetch(&router, "/api/status").await;
    assert!(
        text.contains("regol: data 2026-12-11T00:00:00Z (the PBF's mtime)\n"),
        "{text}"
    );
}

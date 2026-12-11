mod common;

use std::{
    future::Future,
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{Router, http::StatusCode};
use common::{get, get_query, post_form, post_raw, send};
use regol_server::{
    interpreter::{self, Interpreter, Limits, Outcome},
    library::{LibraryHandle, Served},
};
use serde_json::Value;

const QUERY: &str = "[out:json];node[amenity=fuel](51.16,6.60,51.24,6.80);out body 3;";
/// A query that takes about a second on the fixture in a debug build.
const SLOW: &str = "[out:json];node(51.16,6.60,51.24,6.80)->.a;way(bn.a);out count;";

fn limits() -> Limits {
    Limits {
        max_timeout: Duration::from_secs(180),
        queue_wait: Duration::from_secs(15),
        slots: 2,
    }
}

fn app(limits: Limits, served: Option<Served>) -> (Router, Interpreter) {
    let handle = Arc::new(LibraryHandle::default());
    if let Some(served) = served {
        handle.swap(served);
    }
    let interpreter = Interpreter::new(handle, limits);
    let progress = Arc::new(regol_server::library::Progress::default());
    (
        regol_server::router(interpreter.clone(), progress),
        interpreter,
    )
}

fn ready(limits: Limits) -> (Router, Interpreter) {
    app(limits, Some(common::served(common::fixture())))
}

fn json(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap()
}

#[tokio::test]
async fn post_form_and_get_agree() {
    let (router, _) = ready(limits());
    let (status, headers, form) = send(&router, post_form(QUERY)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "application/json");
    assert_eq!(json(&form)["elements"].as_array().unwrap().len(), 3);
    assert_eq!(send(&router, get_query(QUERY)).await.2, form);
    assert_eq!(send(&router, post_raw(QUERY)).await.2, form);
}

#[tokio::test]
async fn compile_error_is_400_html() {
    let (router, _) = ready(limits());
    let (status, headers, body) = send(&router, post_form("[out:json];\nnode(1);\nout;")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    let body = String::from_utf8(body).unwrap();
    assert!(
        body.contains("<strong style=\"color:#FF0000\">Error</strong>: line 2: static error: "),
        "{body}"
    );
}

#[tokio::test]
async fn engine_header_on_every_response() {
    let (router, _) = ready(limits());
    let (not_ready, _) = app(limits(), None);
    let requests = [
        (&router, post_form(QUERY), StatusCode::OK),
        (&router, post_form("node(1);out;"), StatusCode::BAD_REQUEST),
        (&router, get("/nowhere"), StatusCode::NOT_FOUND),
        (
            &router,
            axum::http::Request::delete("/api/interpreter")
                .body(axum::body::Body::empty())
                .unwrap(),
            StatusCode::METHOD_NOT_ALLOWED,
        ),
        (
            &not_ready,
            post_form(QUERY),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
    ];
    for (router, request, expected) in requests {
        let (status, headers, _) = send(router, request).await;
        assert_eq!(status, expected);
        assert_eq!(headers["x-osm-query-engine"], "regol-server");
    }
}

#[tokio::test]
async fn timeout_remark_exact() {
    let (router, _) = ready(Limits {
        max_timeout: Duration::ZERO,
        ..limits()
    });
    let (status, _, body) = send(&router, post_form(QUERY)).await;
    assert_eq!(status, StatusCode::OK);
    let body = json(&body);
    assert_eq!(body["elements"], Value::Array(Vec::new()));
    assert_eq!(
        body["remark"],
        "runtime error: Query timed out in \"query\" at line 1 after 0 seconds."
    );
}

#[tokio::test]
async fn budget_remark_exact() {
    // Too few coordinates for any way to be read.
    let tiny = regol::Limits {
        max_coordinates: 1,
        ..regol::Limits::default()
    };
    let (router, _) = app(limits(), Some(common::served(common::fixture_with(tiny))));
    let ql = "[out:json];way[highway=pedestrian](51.16,6.60,51.24,6.80);out body 1;";
    let (status, _, body) = send(&router, post_form(ql)).await;
    assert_eq!(status, StatusCode::OK);
    let body = json(&body);
    assert_eq!(body["elements"], Value::Array(Vec::new()));
    assert_eq!(
        body["remark"],
        "runtime error: Query run out of memory using about 0 MB of RAM. (regol: $set1: resource limit exceeded: way coordinates)"
    );
}

#[tokio::test]
async fn not_ready_is_503_retry_after() {
    let (router, _) = app(limits(), None);
    let (status, headers, _) = send(&router, post_form(QUERY)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers["retry-after"], "30");
}

#[tokio::test]
async fn queue_waits_before_429() {
    let one_slot = |wait| Limits {
        queue_wait: Duration::from_secs(wait),
        slots: 1,
        ..limits()
    };

    // The slot is busy for 500 ms; the request waits for it and succeeds.
    let (router, interpreter) = ready(one_slot(2));
    let busy = Arc::clone(interpreter.slots())
        .acquire_owned()
        .await
        .unwrap();
    let request = tokio::spawn(async move { send(&router, post_form(QUERY)).await.0 });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !request.is_finished(),
        "the request did not wait for the slot"
    );
    drop(busy);
    assert_eq!(request.await.unwrap(), StatusCode::OK);

    // Without a queue wait, the same situation is 429.
    let (router, interpreter) = ready(one_slot(0));
    let _busy = Arc::clone(interpreter.slots())
        .acquire_owned()
        .await
        .unwrap();
    let (status, _, _) = send(&router, post_form(QUERY)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn queue_wait_never_exceeds_half_the_query_timeout() {
    let (router, interpreter) = ready(Limits {
        queue_wait: Duration::from_secs(30),
        slots: 1,
        ..limits()
    });
    let _busy = Arc::clone(interpreter.slots())
        .acquire_owned()
        .await
        .unwrap();
    let started = Instant::now();
    let ql = "[out:json][timeout:2];node[amenity=fuel](51.16,6.60,51.24,6.80);out;";
    let (status, _, _) = send(&router, post_form(ql)).await;
    let waited = started.elapsed();
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(
        waited >= Duration::from_millis(900) && waited < Duration::from_millis(1800),
        "{waited:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn four_parallel_queries_on_two_slots_all_answer() {
    // Review Focus 5: a burst of four navigation queries on a 2-core box.
    let (router, interpreter) = ready(limits());
    let busy = Arc::clone(interpreter.slots())
        .acquire_many_owned(2)
        .await
        .unwrap();
    let requests: Vec<_> = (0..4)
        .map(|_| {
            let router = router.clone();
            tokio::spawn(async move { send(&router, post_form(QUERY)).await.0 })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        requests.iter().all(|request| !request.is_finished()),
        "a request did not wait for a slot"
    );
    drop(busy);
    for request in requests {
        assert_eq!(request.await.unwrap(), StatusCode::OK);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn admission_refuses_beyond_four_waiters_per_slot() {
    let (router, interpreter) = ready(Limits {
        slots: 1,
        ..limits()
    });
    let busy = Arc::clone(interpreter.slots())
        .acquire_owned()
        .await
        .unwrap();
    let waiting: Vec<_> = (0..4)
        .map(|_| {
            let router = router.clone();
            tokio::spawn(async move { send(&router, post_form(QUERY)).await.0 })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(waiting.iter().all(|request| !request.is_finished()));

    // One more is refused at once instead of waiting.
    let started = Instant::now();
    let (status, _, _) = send(&router, post_form(QUERY)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(started.elapsed() < Duration::from_secs(2));

    drop(busy);
    for request in waiting {
        assert_eq!(request.await.unwrap(), StatusCode::OK);
    }
}

#[tokio::test]
async fn request_body_is_capped_at_one_mib() {
    let (router, _) = ready(limits());
    let body = vec![b' '; interpreter::MAX_REQUEST_BYTES + 1];
    let request = axum::http::Request::post("/api/interpreter")
        .body(axum::body::Body::from(body))
        .unwrap();
    assert_eq!(
        send(&router, request).await.0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_wait_counts_against_the_query_timeout() {
    let (router, interpreter) = ready(Limits {
        slots: 1,
        ..limits()
    });
    let busy = Arc::clone(interpreter.slots())
        .acquire_owned()
        .await
        .unwrap();
    let started = Instant::now();
    let ql = SLOW.replace("[out:json]", "[out:json][timeout:1]");
    let request = tokio::spawn(async move { send(&router, post_form(&ql)).await });
    // The wait is capped at half the query's 1 s, so the request gets its 429
    // at 500 ms, before the slot frees at 900 ms: a 429 lets the client move
    // on, where the timeout remark would end its chain.
    tokio::time::sleep(Duration::from_millis(900)).await;
    drop(busy);
    let (status, _, _) = request.await.unwrap();
    let elapsed = started.elapsed();
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(elapsed < Duration::from_millis(1500), "{elapsed:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slot_freed_in_the_first_half_runs_the_query() {
    let (router, interpreter) = ready(Limits {
        slots: 1,
        ..limits()
    });
    let busy = Arc::clone(interpreter.slots())
        .acquire_owned()
        .await
        .unwrap();
    let ql = QUERY.replace("[out:json]", "[out:json][timeout:4]");
    let request = tokio::spawn(async move { send(&router, post_form(&ql)).await });
    // The slot frees after 500 ms of the query's 4 s; more than half remains.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!request.is_finished(), "the request did not wait");
    drop(busy);
    let (status, _, body) = request.await.unwrap();
    assert_eq!(status, StatusCode::OK);
    let body = json(&body);
    assert_eq!(body.get("remark"), None);
    assert_eq!(body["elements"].as_array().unwrap().len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_frees_the_slot() {
    let (router, interpreter) = ready(Limits {
        slots: 1,
        ..limits()
    });
    let slots = Arc::clone(interpreter.slots());
    let started = Instant::now();
    let (status, _, _) = send(&router, post_form(SLOW)).await;
    let full = started.elapsed();
    assert_eq!(status, StatusCode::OK);
    assert!(
        full > Duration::from_millis(300),
        "the slow query took only {full:?}; pick a slower one"
    );

    // The client goes away as soon as the query holds its slot: hyper then
    // drops the handler's future.
    let started = Instant::now();
    let request = tokio::spawn(async move { send(&router, post_form(SLOW)).await });
    while slots.available_permits() == 1 {
        assert!(started.elapsed() < Duration::from_secs(5), "never started");
        tokio::task::yield_now().await;
    }
    request.abort();
    while slots.available_permits() == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let held = started.elapsed();
    assert!(
        held < full / 2,
        "the slot stayed taken for {held:?} of the query's {full:?}"
    );
}

#[test]
fn cancelled_deadline_is_cancelled() {
    let served = common::served(common::fixture());
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap();
    let deadline = interpreter::Deadline::new(Instant::now(), Duration::from_secs(60));
    deadline.cancel();
    let request = interpreter::compile(QUERY).unwrap();
    assert!(matches!(
        interpreter::run(&served, request, &deadline, &pool),
        Outcome::Cancelled
    ));
}

#[tokio::test]
async fn dropping_the_execution_cancels_the_query() {
    let served = Arc::new(common::served(common::fixture()));
    // The pool's only thread is blocked, so the query cannot finish before the drop.
    let pool = Arc::new(
        rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap(),
    );
    let (release, blocked) = std::sync::mpsc::channel::<()>();
    pool.spawn(move || {
        let _ = blocked.recv();
    });
    let slots = Arc::new(tokio::sync::Semaphore::new(1));
    let permit = Arc::clone(&slots).acquire_owned().await.unwrap();
    let deadline = interpreter::Deadline::new(Instant::now(), Duration::from_secs(60));
    let request = interpreter::compile(SLOW).unwrap();
    let mut execution = Box::pin(interpreter::execute(
        served,
        request,
        deadline.clone(),
        pool,
        permit,
    ));
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(execution.as_mut().poll(&mut context).is_pending());
    assert!(!deadline.is_cancelled());

    drop(execution);
    assert!(deadline.is_cancelled());

    // The query sees the flag at its first check and gives its slot back.
    release.send(()).unwrap();
    let started = Instant::now();
    while slots.available_permits() == 0 {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the slot stayed taken"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[test]
fn deadline_beyond_instant_range_never_expires() {
    let deadline = interpreter::Deadline::new(Instant::now(), Duration::MAX);
    assert!(!deadline.is_expired());
    assert_eq!(deadline.timeout(), Duration::MAX);
}

#[test]
fn internal_failure_is_a_runtime_error_400() {
    let response = interpreter::respond(Outcome::Failed(
        "way 7: node IDs and geometry are not aligned".into(),
    ));
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(http_body_util::BodyExt::collect(response.into_body()))
        .unwrap()
        .to_bytes();
    let body = String::from_utf8(body.to_vec()).unwrap();
    assert!(
        body.contains(
            "Error</strong>: line 1: runtime error: way 7: node IDs and geometry are not aligned"
        ),
        "{body}"
    );
}

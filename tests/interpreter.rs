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
const BOUND: Duration = Duration::from_secs(10);

async fn wait_for_waiters(interpreter: &Interpreter, available: usize) {
    tokio::time::timeout(BOUND, async {
        while interpreter.available_waiters() != available {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("admission count did not settle");
}

fn assert_fuel((status, _, bytes): (StatusCode, axum::http::HeaderMap, Vec<u8>)) {
    assert_eq!(status, StatusCode::OK);
    let response = json(&bytes);
    assert!(response.get("remark").is_none());
    let ids = response["elements"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_u64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(ids, [274813698, 309941896, 434538016]);
}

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

    // The request is admitted while the slot is busy.
    let (router, interpreter) = ready(one_slot(2));
    let busy = Arc::clone(interpreter.slots()).try_acquire_owned().unwrap();
    let request = tokio::spawn(async move { send(&router, post_form(QUERY)).await });
    wait_for_waiters(&interpreter, 3).await;
    assert!(
        !request.is_finished(),
        "the request did not wait for the slot"
    );
    drop(busy);
    assert_fuel(tokio::time::timeout(BOUND, request).await.unwrap().unwrap());

    // Without a queue wait, the same situation is 429.
    let (router, interpreter) = ready(one_slot(0));
    let _busy = Arc::clone(interpreter.slots()).try_acquire_owned().unwrap();
    let (status, _, _) = tokio::time::timeout(BOUND, send(&router, post_form(QUERY)))
        .await
        .unwrap();
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn queue_wait_never_exceeds_half_the_query_timeout() {
    let (router, interpreter) = ready(Limits {
        queue_wait: Duration::from_secs(30),
        slots: 1,
        ..limits()
    });
    let _busy = Arc::clone(interpreter.slots()).try_acquire_owned().unwrap();
    let started = Instant::now();
    let ql = "[out:json][timeout:2];node[amenity=fuel](51.16,6.60,51.24,6.80);out;";
    let (status, _, _) = tokio::time::timeout(BOUND, send(&router, post_form(ql)))
        .await
        .unwrap();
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
        .try_acquire_many_owned(2)
        .unwrap();
    let requests: Vec<_> = (0..4)
        .map(|_| {
            let router = router.clone();
            tokio::spawn(async move { send(&router, post_form(QUERY)).await })
        })
        .collect();
    wait_for_waiters(&interpreter, 4).await;
    assert!(
        requests.iter().all(|request| !request.is_finished()),
        "a request did not wait for a slot"
    );
    drop(busy);
    for request in requests {
        assert_fuel(tokio::time::timeout(BOUND, request).await.unwrap().unwrap());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn admission_refuses_beyond_four_waiters_per_slot() {
    let (router, interpreter) = ready(Limits {
        slots: 1,
        ..limits()
    });
    let busy = Arc::clone(interpreter.slots()).try_acquire_owned().unwrap();
    let waiting: Vec<_> = (0..4)
        .map(|_| {
            let router = router.clone();
            tokio::spawn(async move { send(&router, post_form(QUERY)).await })
        })
        .collect();
    wait_for_waiters(&interpreter, 0).await;
    assert!(waiting.iter().all(|request| !request.is_finished()));

    // One more is refused at once instead of waiting.
    let started = Instant::now();
    let (status, _, _) = tokio::time::timeout(BOUND, send(&router, post_form(QUERY)))
        .await
        .unwrap();
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(started.elapsed() < Duration::from_secs(2));

    drop(busy);
    for request in waiting {
        assert_fuel(tokio::time::timeout(BOUND, request).await.unwrap().unwrap());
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
    let busy = Arc::clone(interpreter.slots()).try_acquire_owned().unwrap();
    let started = Instant::now();
    let ql = QUERY.replace("[out:json]", "[out:json][timeout:1]");
    let request = tokio::spawn(async move { send(&router, post_form(&ql)).await });
    // Keep the slot occupied until the request reaches its half-time limit.
    wait_for_waiters(&interpreter, 3).await;
    let (status, _, _) = tokio::time::timeout(BOUND, request).await.unwrap().unwrap();
    drop(busy);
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
    let busy = Arc::clone(interpreter.slots()).try_acquire_owned().unwrap();
    let ql = QUERY.replace("[out:json]", "[out:json][timeout:4]");
    let request = tokio::spawn(async move { send(&router, post_form(&ql)).await });
    // Release on admission, while more than half the timeout remains.
    wait_for_waiters(&interpreter, 3).await;
    assert!(!request.is_finished(), "the request did not wait");
    drop(busy);
    assert_fuel(tokio::time::timeout(BOUND, request).await.unwrap().unwrap());
}

#[tokio::test]
async fn socket_close_releases_admission() {
    use tokio::io::AsyncWriteExt;
    let (router, interpreter) = ready(Limits {
        slots: 1,
        ..limits()
    });
    let _busy = interpreter.slots().try_acquire().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    tokio::time::timeout(BOUND, async {
        let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
        client.write_all(format!("POST /api/interpreter HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{QUERY}", QUERY.len()).as_bytes()).await.unwrap();
        wait_for_waiters(&interpreter, 3).await;
        drop(client);
        // Keep the slot occupied. Only disconnect can restore admission
        // before the 15 second queue timer.
        wait_for_waiters(&interpreter, 4).await;
    }).await.unwrap();
    server.abort();
}

#[test]
fn slot_freed_while_compiler_is_blocked_obeys_both_cutoffs() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(async {
            for (queue_wait, max_timeout) in [
                (Duration::from_secs(15), Duration::from_millis(200)),
                (Duration::from_millis(100), interpreter::DEFAULT_TIMEOUT),
            ] {
                let (router, interpreter) = ready(Limits {
                    slots: 1,
                    queue_wait,
                    max_timeout,
                });
                let busy = interpreter.slots().try_acquire().unwrap();
                let (ready, blocked) = tokio::sync::oneshot::channel();
                let (release, latch) = std::sync::mpsc::channel::<()>();
                let worker = tokio::task::spawn_blocking(move || {
                    ready.send(()).unwrap();
                    latch.recv_timeout(BOUND).unwrap();
                });
                tokio::time::timeout(BOUND, blocked).await.unwrap().unwrap();
                let request = tokio::spawn(async move { send(&router, post_raw(QUERY)).await });
                wait_for_waiters(&interpreter, 3).await;
                tokio::time::sleep(Duration::from_millis(250)).await;
                drop(busy);
                release.send(()).unwrap();
                tokio::time::timeout(BOUND, worker).await.unwrap().unwrap();
                let (status, _, _) = tokio::time::timeout(BOUND, request).await.unwrap().unwrap();
                assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
            }
            let (idle, _) = ready(Limits {
                slots: 1,
                queue_wait: Duration::ZERO,
                ..limits()
            });
            assert_fuel(send(&idle, post_raw(QUERY)).await);
        });
}

#[tokio::test]
async fn undrained_responses_are_bounded_separately() {
    use tower::ServiceExt;
    let (router, interpreter) = ready(Limits {
        slots: 1,
        ..limits()
    });
    let mut held = Vec::new();
    for _ in 0..2 {
        let response = router.clone().oneshot(post_raw(QUERY)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        held.push(response.into_body());
    }
    assert_eq!(interpreter.slots().available_permits(), 1);
    assert_eq!(
        send(&router, post_raw(QUERY)).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    held.pop();
    assert_fuel(send(&router, post_raw(QUERY)).await);
}

#[tokio::test]
async fn slow_upload_uses_original_arrival_and_has_separate_capacity() {
    use axum::{
        body::{Body, Bytes},
        http::Request,
    };
    use futures_util::stream;
    use tower::ServiceExt;
    let upload = |delay| {
        let stream = stream::once(async move {
            tokio::time::sleep(delay).await;
            let ql = QUERY.replace("[out:json]", "[out:json][timeout:1]");
            Ok::<_, std::io::Error>(Bytes::from(ql))
        });
        Request::post("/api/interpreter")
            .body(Body::from_stream(stream))
            .unwrap()
    };
    let (router, interpreter) = ready(Limits {
        slots: 1,
        max_timeout: Duration::from_secs(2),
        ..limits()
    });
    let mut uploads = Vec::new();
    for _ in 0..4 {
        let mut pending = Box::pin(router.clone().oneshot(upload(BOUND)));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(pending.as_mut().poll(&mut cx).is_pending());
        uploads.push(pending);
    }
    assert_eq!(interpreter.available_waiters(), 4);
    assert_eq!(
        send(&router, post_raw(QUERY)).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    let pending = uploads.pop().unwrap();
    let response = tokio::time::timeout(Duration::from_secs(4), pending)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    assert_eq!(response.headers()["x-osm-query-engine"], "regol-server");
    drop(uploads);
    let (status, _, body) = send(&router, upload(Duration::from_millis(1100))).await;
    assert_eq!(status, StatusCode::OK);
    let answer = json(&body);
    assert_eq!(answer["elements"], serde_json::json!([]));
    assert_eq!(
        answer["remark"],
        interpreter::timeout_remark(Duration::from_secs(1))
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
    let (ready, paused) = tokio::sync::oneshot::channel();
    pool.spawn(move || {
        let _ = ready.send(());
        let _ = blocked.recv_timeout(BOUND);
    });
    tokio::time::timeout(BOUND, paused).await.unwrap().unwrap();
    let slots = Arc::new(tokio::sync::Semaphore::new(1));
    let deadline = interpreter::Deadline::new(Instant::now(), Duration::from_secs(60));

    // Use the real Axum connection driver and the same execution future as
    // the interpreter. Keep a clone of its deadline to observe cancellation
    // before allowing the only worker to return.
    let route = {
        let deadline = deadline.clone();
        let slots = slots.clone();
        axum::routing::get(move || async move {
            let permit = slots.try_acquire_owned().unwrap();
            let request = interpreter::compile(QUERY).unwrap();
            interpreter::respond(
                interpreter::execute(served, request, deadline, pool, permit).await,
            )
        })
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/", route))
            .await
            .unwrap();
    });
    tokio::time::timeout(BOUND / 2, async {
        use tokio::io::AsyncWriteExt;
        let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        while slots.available_permits() != 0 {
            tokio::task::yield_now().await;
        }
        assert!(!deadline.is_cancelled());
        drop(client);
        while !deadline.is_cancelled() {
            tokio::task::yield_now().await;
        }
        release.send(()).unwrap();
        let _returned = slots.acquire().await.unwrap();
    })
    .await
    .unwrap();
    server.abort();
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

#[tokio::test]
async fn qt_limits_use_lowest_typed_ids_in_either_order() {
    let (router, _) = ready(limits());
    let prefix = "[out:json];(node[amenity=fuel](51.16,6.60,51.24,6.80);way[amenity=fuel](51.16,6.60,51.24,6.80);rel[public_transport=stop_area](51.16,6.60,51.24,6.80););out ids";
    let query = |modifiers: &'static str| {
        let ql = format!("{prefix} {modifiers};");
        let router = router.clone();
        async move {
            let (status, _, body) = send(&router, post_raw(&ql)).await;
            assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
            let answer = json(&body);
            assert!(answer.get("remark").is_none());
            answer["elements"].as_array().unwrap().clone()
        }
    };
    let all = query("").await;
    assert!(
        ["node", "way", "relation"]
            .iter()
            .all(|kind| all.iter().any(|e| e["type"] == *kind))
    );
    for modifier in ["qt 3", "3 qt"] {
        assert_eq!(query(modifier).await, &all[..3]);
    }
    let ways = all.iter().position(|e| e["type"] == "way").unwrap();
    let ql = format!("{prefix} qt {};", ways + 2);
    let response = send(&router, post_raw(&ql)).await;
    assert_eq!(
        json(&response.2)["elements"].as_array().unwrap(),
        &all[..ways + 2]
    );
}

#[tokio::test]
async fn unusable_geometry_refuses_but_missing_external_member_is_allowed() {
    let gol = regol_server::library::open_gol(common::edges_path()).unwrap();
    let (router, _) = app(limits(), Some(common::served(gol)));
    let ql = "[out:json];rel[name=Broken](51.16,6.60,51.24,6.80);map_to_area->.a;node(area.a);out;";
    let (status, headers, body) = send(&router, post_raw(ql)).await;
    let text = String::from_utf8(body).unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert_eq!(headers["x-osm-query-engine"], "regol-server");
    assert!(
        text.contains("runtime error: incomplete selection"),
        "{text}"
    );
    let ql = "[out:json];rel[route=hiking](51.16,6.60,51.24,6.80);out body geom;";
    let (status, _, body) = send(&router, post_raw(ql)).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let answer = json(&body);
    assert!(answer.get("remark").is_none());
    assert_eq!(answer["elements"][0]["id"], 22);
    assert_eq!(
        answer["elements"][0]["members"].as_array().unwrap().len(),
        1
    );
}

#[tokio::test]
async fn cumulative_budget_covers_streamed_and_repeated_outputs() {
    let (router, _) = ready(limits());
    for ql in [
        "[out:json];nwr(51.16,6.60,51.24,6.80);out;",
        "[out:json];way(51.16,6.60,51.24,6.80);out ids;out ids;out ids;out ids;out ids;",
    ] {
        let (status, _, bytes) = send(&router, post_raw(ql)).await;
        assert_eq!(status, StatusCode::OK);
        let answer = json(&bytes);
        assert_eq!(
            answer["remark"],
            interpreter::budget_remark("cumulative output feature limit reached"),
            "{ql}"
        );
        assert_eq!(answer["elements"], serde_json::json!([]));
    }
}

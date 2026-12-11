mod common;

use std::{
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
async fn queue_wait_never_exceeds_query_timeout() {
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
    let ql = "[out:json][timeout:1];node[amenity=fuel](51.16,6.60,51.24,6.80);out;";
    let (status, _, _) = send(&router, post_form(ql)).await;
    let waited = started.elapsed();
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(
        waited >= Duration::from_millis(900) && waited < Duration::from_secs(5),
        "{waited:?}"
    );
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

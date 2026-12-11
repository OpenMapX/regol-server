//! `/api/interpreter`: request parsing, admission, slots and queue, execution
//! and the Overpass wording of errors.

use std::{
    io::{self, Write},
    ops::ControlFlow,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use regol::{Feature, Geometry, source::Source};
use regol_overpass::{
    Counts, ExecutedGroup, FeatureStatus, GroupData, OutputGroup, OutputSink, Request,
    compile_request, execute_stream_parallel,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{
    config::Config,
    library::{LibraryHandle, Served},
    overpass_json::{self, COPYRIGHT, ResponseMeta},
};

/// Overpass's default `[timeout:…]`.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(180);
/// The largest response body, matching the OpenMapX client's cap.
pub const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
/// The largest request body.
pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;
/// Requests that may wait for a slot, per slot. Beyond that a request gets 429 at once.
pub const WAITERS_PER_SLOT: usize = 4;
/// `Retry-After` while no GOL is in service.
pub const NOT_READY_RETRY_AFTER_SECONDS: u64 = 30;

const BUSY: &str = "runtime error: All query slots are busy. Please retry later.";

#[derive(Clone, Debug)]
pub struct Limits {
    /// The cap on a query's `[timeout:…]`.
    pub max_timeout: Duration,
    /// How long a request waits for a slot before 429.
    pub queue_wait: Duration,
    /// Queries that execute at the same time.
    pub slots: usize,
}

impl Limits {
    pub fn from_config(config: &Config) -> Self {
        Self {
            max_timeout: Duration::from_secs(config.max_timeout_seconds),
            queue_wait: Duration::from_secs(config.queue_wait_seconds),
            slots: config.max_concurrent_queries,
        }
    }

    /// The query's `[timeout:…]`, or Overpass's default, capped by the server.
    pub fn timeout_for(&self, requested: Option<u64>) -> Duration {
        requested
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_TIMEOUT)
            .min(self.max_timeout)
    }

    /// Requests admitted to wait for a slot.
    pub fn waiters(&self) -> usize {
        self.slots
            .saturating_mul(WAITERS_PER_SLOT)
            .min(Semaphore::MAX_PERMITS)
    }
}

/// The result of one query.
#[derive(Debug)]
pub enum Outcome {
    /// HTTP 200 with elements.
    Elements(Vec<u8>),
    /// HTTP 200 with no elements and an Overpass runtime remark.
    Remark { body: Vec<u8>, remark: String },
    /// HTTP 400 with an Overpass-style error page, for example `line 1: static error: …`.
    Refused(String),
    /// An internal failure, such as a misaligned way or a panic. It is logged and
    /// answered like other runtime errors, with HTTP 400, so that OpenMapX can
    /// move on to a local Overpass.
    Failed(String),
    /// The client went away before the answer was ready.
    Cancelled,
}

/// When a query must stop: its deadline, counted from the request's arrival,
/// or the client going away.
#[derive(Clone, Debug)]
pub struct Deadline {
    /// `None` when `start + timeout` is beyond what `Instant` can hold: never.
    at: Option<Instant>,
    timeout: Duration,
    cancelled: Arc<AtomicBool>,
}

impl Deadline {
    /// `timeout` after `start`.
    pub fn new(start: Instant, timeout: Duration) -> Self {
        Self {
            at: start.checked_add(timeout),
            timeout,
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The query's whole timeout, as the timeout remark reports it.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Stop the query at its next check.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    pub fn is_expired(&self) -> bool {
        self.at.is_some_and(|at| Instant::now() >= at)
    }
}

/// Cancels the query when the request's future is dropped, as when the client
/// disconnects, so that the query gives its slot back at its next check.
struct CancelOnDrop(Deadline);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Compile QL, turning regol's `Line N: …` into Overpass's `line N: static error: …`.
pub fn compile(ql: &str) -> Result<Request, String> {
    compile_request(ql, None).map_err(|message| {
        let (line, text) = message
            .strip_prefix("Line ")
            .and_then(|rest| rest.split_once(": "))
            .filter(|(line, _)| line.parse::<u32>().is_ok())
            .unwrap_or(("1", message.as_str()));
        format!("line {line}: static error: {text}")
    })
}

pub fn timeout_remark(timeout: Duration) -> String {
    format!(
        "runtime error: Query timed out in \"query\" at line 1 after {} seconds.",
        timeout.as_secs()
    )
}

pub fn budget_remark(detail: &str) -> String {
    format!("runtime error: Query run out of memory using about 0 MB of RAM. (regol: {detail})")
}

/// Execute a compiled query and serialise the answer, all before `deadline`.
pub fn run(
    served: &Served,
    request: Request,
    deadline: &Deadline,
    pool: &rayon::ThreadPool,
) -> Outcome {
    let meta = ResponseMeta::new(served.timestamp_osm_base.clone());
    let remark = |remark: String| {
        let mut body = Vec::new();
        overpass_json::write_remark(&mut body, &meta, &remark).expect("write to memory");
        Outcome::Remark { body, remark }
    };
    if deadline.is_cancelled() {
        return Outcome::Cancelled;
    }
    // The time ran out while the request waited for a slot.
    if deadline.is_expired() {
        return remark(timeout_remark(deadline.timeout()));
    }

    let expired = AtomicBool::new(false);
    let check = || {
        if deadline.is_cancelled() {
            Err("regol-server: the client went away".to_owned())
        } else if deadline.is_expired() {
            expired.store(true, Ordering::Relaxed);
            Err("regol-server: deadline reached".to_owned())
        } else {
            Ok(())
        }
    };
    let mut groups = Groups(Vec::new());
    if let Err(message) =
        execute_stream_parallel(&served.library, request, &mut groups, &check, pool, &|_| {})
    {
        return if deadline.is_cancelled() {
            Outcome::Cancelled
        } else if expired.load(Ordering::Relaxed) {
            remark(timeout_remark(deadline.timeout()))
        } else if is_budget_error(&message) {
            remark(budget_remark(&message))
        } else {
            Outcome::Refused(format!("line 1: runtime error: {message}"))
        };
    }

    let mut out = Capped {
        body: Vec::new(),
        deadline,
        writes: 0,
    };
    match overpass_json::write_response(&mut out, &meta, groups.0) {
        Ok(()) => Outcome::Elements(out.body),
        Err(error) => match classify(&error) {
            Failure::Cancelled => Outcome::Cancelled,
            Failure::TimedOut => remark(timeout_remark(deadline.timeout())),
            Failure::Budget(detail) => remark(budget_remark(&detail)),
            Failure::Other => Outcome::Failed(error.to_string()),
        },
    }
}

/// The regol-overpass messages that report a data-dependent budget, in lower
/// case: a smaller bounding box may avoid them. Limits on the shape of the
/// query, such as nesting depth, and invalid data are not budgets and stay
/// runtime errors.
const BUDGET_MESSAGES: &[&str] = &[
    "intermediate feature limit reached",
    "too many search windows",
    "reference vertex limit",
    "exceed the query memory budget",
    "exceeds the deduplication memory budget",
    "exceeds the intermediate feature budget",
    "exceeds the work budget",
    "exceed the probe budget",
    "exceeds the named-area lookup limit",
];

/// The names of regol's `Error::Limit` that are work and size budgets of
/// `regol::Limits`, which grow with the query's reach. Its other limits, such
/// as `R-tree depth`, `GOL tile blob size` or `GOL tile address space`, guard
/// against a corrupt GOL or deep nesting and stay runtime errors.
pub const REGOL_BUDGET_LIMITS: &[&str] = &[
    "assembled geometry coordinates",
    "connected feature coordinates",
    "connected feature traversal",
    "feature references",
    "geometry traversal steps",
    "relation members",
    "spatial traversal steps",
    "tag lookup",
    "tags",
    "tile directory traversal",
    "way coordinates",
    "way node IDs",
];

/// regol-overpass reports its budgets as messages; regol's `Error::Limit`
/// reaches them as `resource limit exceeded: <name>`.
pub fn is_budget_error(message: &str) -> bool {
    let message = message.to_lowercase();
    BUDGET_MESSAGES
        .iter()
        .any(|needle| message.contains(needle))
        || REGOL_BUDGET_LIMITS.iter().any(|name| {
            message.contains(&format!("resource limit exceeded: {}", name.to_lowercase()))
        })
}

enum Failure {
    Cancelled,
    TimedOut,
    Budget(String),
    Other,
}

fn classify(error: &io::Error) -> Failure {
    let Some(inner) = error.get_ref() else {
        return Failure::Other;
    };
    if inner.is::<Cancelled>() {
        Failure::Cancelled
    } else if inner.is::<TimedOut>() {
        Failure::TimedOut
    } else if inner.is::<TooLarge>() {
        Failure::Budget(TooLarge.to_string())
    } else if let Some(limit @ regol::Error::Limit(_)) = inner.downcast_ref::<regol::Error>()
        && is_budget_error(&limit.to_string())
    {
        Failure::Budget(limit.to_string())
    } else {
        Failure::Other
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the client went away while the response was written")]
struct Cancelled;

#[derive(Debug, thiserror::Error)]
#[error("deadline reached while writing the response")]
struct TimedOut;

#[derive(Debug, thiserror::Error)]
#[error("response exceeds {} MiB", MAX_RESPONSE_BYTES / 1024 / 1024)]
struct TooLarge;

/// An in-memory response that enforces the size cap, the deadline and
/// cancellation, so that a failure can still become a remark with no partial
/// elements.
struct Capped<'d> {
    body: Vec<u8>,
    deadline: &'d Deadline,
    writes: u32,
}

impl Write for Capped<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.writes = self.writes.wrapping_add(1);
        if self.writes.is_multiple_of(1024) {
            if self.deadline.is_cancelled() {
                return Err(io::Error::other(Cancelled));
            }
            if self.deadline.is_expired() {
                return Err(io::Error::other(TimedOut));
            }
        }
        if self.body.len() + data.len() > MAX_RESPONSE_BYTES {
            return Err(io::Error::other(TooLarge));
        }
        self.body.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Collects output groups, like regol-overpass's `execute_groups`, from the parallel executor.
struct Groups<'a, S: Source>(Vec<ExecutedGroup<'a, S>>);

impl<'a, S: Source> OutputSink<'a, S> for Groups<'a, S> {
    type Prepared = ();
    type Preparation = ();

    fn group(
        &mut self,
        group: OutputGroup<'_>,
        counts: Option<Counts>,
    ) -> Result<ControlFlow<()>, String> {
        self.0.push(ExecutedGroup {
            name: group.name.into(),
            mode: group.mode,
            explicit_mode: group.explicit_mode,
            limit: group.limit,
            detail: group.detail,
            order: group.order,
            data: counts.map_or_else(|| GroupData::Features(Vec::new()), GroupData::Count),
        });
        Ok(ControlFlow::Continue(()))
    }

    fn feature(
        &mut self,
        group: OutputGroup<'_>,
        feature: Feature<'a, S>,
        _: Option<Geometry>,
        _: Option<()>,
    ) -> Result<FeatureStatus, String> {
        match self.0.get_mut(group.index).map(|group| &mut group.data) {
            Some(GroupData::Features(features)) => {
                features.push(feature);
                Ok(FeatureStatus::Accepted)
            }
            _ => Err(format!("output group {} was not introduced", group.index)),
        }
    }
}

/// The shared state of the interpreter routes.
#[derive(Clone)]
pub struct Interpreter {
    handle: Arc<LibraryHandle>,
    limits: Limits,
    slots: Arc<Semaphore>,
    /// Admission: requests that compile or wait for a slot.
    waiting: Arc<Semaphore>,
    pool: Arc<rayon::ThreadPool>,
}

impl Interpreter {
    pub fn new(handle: Arc<LibraryHandle>, limits: Limits) -> Self {
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("regol-query-{i}"))
            .build()
            .expect("start the query thread pool");
        Self {
            slots: Arc::new(Semaphore::new(limits.slots)),
            waiting: Arc::new(Semaphore::new(limits.waiters())),
            handle,
            limits,
            pool: Arc::new(pool),
        }
    }

    pub fn handle(&self) -> &Arc<LibraryHandle> {
        &self.handle
    }

    /// The query slots; `available_permits` is the free count.
    pub fn slots(&self) -> &Arc<Semaphore> {
        &self.slots
    }

    pub fn routes(self) -> Router {
        Router::new()
            .route("/api/interpreter", get(get_query).post(post_query))
            .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
            .with_state(self)
    }

    async fn answer(&self, ql: String) -> Response {
        let arrived = Instant::now();
        if self.handle.current().is_none() {
            return not_ready();
        }
        // At most `slots × WAITERS_PER_SLOT` requests compile or wait; the rest get 429 at once.
        let Ok(admitted) = Arc::clone(&self.waiting).try_acquire_owned() else {
            return busy();
        };
        // The compilation holds the admission permit until it ends, even when
        // the client goes away and this future is dropped.
        let (admitted, compiled) = match tokio::task::spawn_blocking(move || {
            let compiled = compile(&ql);
            (admitted, compiled)
        })
        .await
        {
            Ok(result) => result,
            Err(error) => return respond(Outcome::Failed(format!("compiler panic: {error}"))),
        };
        let request = match compiled {
            Ok(request) => request,
            Err(message) => return error_page(StatusCode::BAD_REQUEST, &message),
        };
        let timeout = self.limits.timeout_for(request.timeout());
        // The query's time runs from the request's arrival, so that the queue
        // wait and the execution together stay within its timeout.
        let deadline = Deadline::new(arrived, timeout);
        let permit = match Arc::clone(&self.slots).try_acquire_owned() {
            Ok(permit) => permit,
            // Like Overpass's dispatcher, wait for a slot, but only while at
            // least half the query's timeout would remain. A query that starts
            // later would likely end in the timeout remark, which ends the
            // client's chain; a 429 lets it move on.
            Err(_) => {
                let half = timeout / 2;
                let wait = self
                    .limits
                    .queue_wait
                    .min(half)
                    .saturating_sub(arrived.elapsed());
                match tokio::time::timeout(wait, Arc::clone(&self.slots).acquire_owned()).await {
                    Ok(Ok(permit)) if arrived.elapsed() <= half => permit,
                    _ => return busy(),
                }
            }
        };
        drop(admitted);
        // A swap may have happened while the request waited.
        let Some(served) = self.handle.current() else {
            return not_ready();
        };
        respond(execute(served, request, deadline, Arc::clone(&self.pool), permit).await)
    }
}

/// Run a compiled query on the blocking pool while it holds its slot `permit`.
/// Dropping the future, as hyper does when the client disconnects, cancels the
/// query, which then gives its slot back at its next check.
pub async fn execute(
    served: Arc<Served>,
    request: Request,
    deadline: Deadline,
    pool: Arc<rayon::ThreadPool>,
    permit: OwnedSemaphorePermit,
) -> Outcome {
    let cancel = CancelOnDrop(deadline.clone());
    let outcome = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        run(&served, request, &deadline, &pool)
    })
    .await
    .unwrap_or_else(|error| Outcome::Failed(format!("query panic: {error}")));
    drop(cancel);
    outcome
}

/// The HTTP answer for an outcome.
pub fn respond(outcome: Outcome) -> Response {
    match outcome {
        Outcome::Elements(body) | Outcome::Remark { body, .. } => {
            ([(header::CONTENT_TYPE, "application/json")], body).into_response()
        }
        Outcome::Refused(message) => error_page(StatusCode::BAD_REQUEST, &message),
        Outcome::Failed(message) => {
            tracing::error!(%message, "query failed");
            error_page(
                StatusCode::BAD_REQUEST,
                &format!("line 1: runtime error: {message}"),
            )
        }
        Outcome::Cancelled => error_page(
            StatusCode::BAD_REQUEST,
            "line 1: runtime error: The request was cancelled.",
        ),
    }
}

#[derive(serde::Deserialize)]
struct DataParam {
    #[serde(default)]
    data: String,
}

async fn get_query(
    State(interpreter): State<Interpreter>,
    Query(param): Query<DataParam>,
) -> Response {
    interpreter.answer(param.data).await
}

/// A form `data=` field, or, like Overpass, the QL as the raw body.
async fn post_query(
    State(interpreter): State<Interpreter>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    match query_from_body(&headers, &body) {
        Some(ql) => interpreter.answer(ql).await,
        None => error_page(
            StatusCode::BAD_REQUEST,
            "line 1: static error: The request carries no readable query in data.",
        ),
    }
}

fn query_from_body(headers: &HeaderMap, body: &[u8]) -> Option<String> {
    let form = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/x-www-form-urlencoded"))
        || body.starts_with(b"data=");
    let data = form
        .then(|| serde_urlencoded::from_bytes::<Vec<(String, String)>>(body).ok())
        .flatten()
        .and_then(|fields| fields.into_iter().find(|(key, _)| key == "data"))
        .map(|(_, value)| value);
    data.or_else(|| String::from_utf8(body.to_vec()).ok())
}

fn busy() -> Response {
    error_page(StatusCode::TOO_MANY_REQUESTS, BUSY)
}

fn not_ready() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(
            header::RETRY_AFTER,
            HeaderValue::from(NOT_READY_RETRY_AFTER_SECONDS),
        )],
        "regol-server has no GOL in service yet. See /api/status.\n",
    )
        .into_response()
}

/// Overpass's HTML error page.
pub fn error_page(status: StatusCode, message: &str) -> Response {
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0 Strict//EN\" \"http://www.w3.org/TR/xhtml1/DTD/xhtml1-strict.dtd\">\n\
<html xmlns=\"http://www.w3.org/1999/xhtml\" xml:lang=\"en\" lang=\"en\">\n\
<head>\n  <meta http-equiv=\"content-type\" content=\"text/html; charset=utf-8\" lang=\"en\"/>\n  <title>OSM3S Response</title>\n</head>\n\
<body>\n\n<p>{COPYRIGHT}</p>\n<p><strong style=\"color:#FF0000\">Error</strong>: {} </p>\n\n</body>\n</html>\n",
        escape(message)
    );
    (
        status,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        body,
    )
        .into_response()
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The budget messages of the pinned regol-overpass and regol, verbatim.
    /// `tests/budget_messages.rs` finds them in the pinned source, so that a
    /// pin bump that changes one fails there.
    #[test]
    fn budget_messages_are_remarks() {
        for message in [
            "$set1: intermediate feature limit reached. Narrow the set or use a smaller bounding box.",
            "Intermediate sets exceed the query memory budget. Narrow the selectors or use a smaller bounding box.",
            "Foreach exceeds the work budget. Narrow the input sets or reduce the radius.",
            "Foreach exceeds the intermediate feature budget. Narrow the input sets.",
            "Counting exceeds the deduplication memory budget. Narrow the selectors or use a smaller bounding box.",
            "Reference vertex limit reached. Narrow the set or use a smaller bounding box.",
            "Reference vertex limit reached. Narrow the set or its bounds.",
            "$set1: reference vertex limit reached.",
            "wide polygon exceeds the reference vertex limit",
            "polar polygon exceeds the reference vertex limit",
            "polar band exceeds the reference vertex limit",
            "Named-area lookups exceed the probe budget. Use fewer or more specific names.",
            "This name exceeds the named-area lookup limit.",
            "$set1: resource limit exceeded: way coordinates",
            "resource limit exceeded: spatial traversal steps",
            "$set1: resource limit exceeded: tile directory traversal",
            "Area references cover too many search windows. Add a bounding box.",
            "Around references cover too many search windows. Add a bounding box.",
        ] {
            assert!(is_budget_error(message), "not a budget: {message}");
        }
    }

    #[test]
    fn data_and_shape_errors_are_not_budgets() {
        for message in [
            "invalid GOL at 0x1f: string exceeds format limit",
            "invalid GOL at 0x1f: tile depth exceeds zoom levels",
            "invalid GOL at 0x1f: coordinate delta exceeds coordinate domain",
            "invalid GOL at 0x60: zoom step exceeds three",
            "The area index file areas.idx exceeds 4096 bytes.",
            "An Overpass selection exceeds the search window limit.",
            "Foreach block nesting limit reached.",
            "Foreach statement limit reached.",
            "Per-feature condition nesting limit reached.",
            "Per-feature condition limit reached.",
            "tile 1/2/3 is missing or not current",
            "An around reference contains an antipodal segment. Add a bounding box.",
            // regol limits that signal a corrupt GOL or deep nesting.
            "$set1: resource limit exceeded: R-tree depth",
            "resource limit exceeded: GOL tile blob size",
            "resource limit exceeded: GOL tile address space",
            "resource limit exceeded: geometry relation depth",
            "resource limit exceeded: connected relation depth",
            "resource limit exceeded: text tag index bytes",
        ] {
            assert!(!is_budget_error(message), "a budget: {message}");
        }
    }

    #[test]
    fn form_without_data_is_raw_ql() {
        let mut form = HeaderMap::new();
        form.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/x-www-form-urlencoded"),
        );
        let ql = "[out:json];node(1,2,3,4);out;";
        assert_eq!(query_from_body(&form, ql.as_bytes()).as_deref(), Some(ql));
        assert_eq!(
            query_from_body(&form, b"data=node(1%2C2%2C3%2C4)%3Bout%3B").as_deref(),
            Some("node(1,2,3,4);out;")
        );
        assert_eq!(
            query_from_body(&HeaderMap::new(), b"data=out%3B").as_deref(),
            Some("out;")
        );
        assert_eq!(
            query_from_body(&HeaderMap::new(), ql.as_bytes()).as_deref(),
            Some(ql)
        );
    }
}

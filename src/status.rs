//! `/api/status`, `/healthz` and the `healthcheck` subcommand.

use std::{
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream},
    sync::Arc,
    time::{Duration, SystemTime},
};

use axum::{
    Router,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use tokio::sync::Semaphore;

use crate::{
    builder,
    library::{BuildState, LibraryHandle, Progress},
};

#[derive(Clone)]
pub struct Status {
    pub handle: Arc<LibraryHandle>,
    pub progress: Arc<Progress>,
    pub slots: Arc<Semaphore>,
}

impl Status {
    pub fn routes(self) -> Router {
        Router::new()
            .route("/api/status", get(status))
            .route("/healthz", get(health))
            .with_state(self)
    }

    /// Overpass's status lines, then regol's own.
    pub fn text(&self, now: SystemTime) -> (StatusCode, String) {
        let served = self.handle.current();
        let build = match self.progress.get() {
            BuildState::Idle => "idle".to_owned(),
            BuildState::Building => "building".to_owned(),
            BuildState::Failed(message) => format!("failed: {message}"),
        };
        let text = format!(
            "Connected as: 0\n\
             Current time: {}\n\
             Rate limit: 0\n\
             {} slots available now.\n\
             regol: data {}\n\
             regol: gol {}\n\
             regol: build {build}\n",
            builder::rfc3339(now),
            self.slots.available_permits(),
            served.as_ref().map_or_else(
                || "none".to_owned(),
                |served| if served.timestamp_from_mtime {
                    format!("{} (the PBF's mtime)", served.timestamp_osm_base)
                } else {
                    served.timestamp_osm_base.clone()
                }
            ),
            served.as_ref().map_or("none", |served| &served.gol),
        );
        let status = if served.is_some() {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        };
        (status, text)
    }
}

async fn status(State(status): State<Status>) -> Response {
    let (code, text) = status.text(SystemTime::now());
    (
        code,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        text,
    )
        .into_response()
}

async fn health(State(status): State<Status>) -> StatusCode {
    if status.handle.current().is_some() {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

/// Ask the local server's `/healthz`; true only for 200.
pub fn healthcheck(listen: SocketAddr) -> Result<bool, String> {
    let ip = match listen.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    let address = SocketAddr::new(ip, listen.port());
    let timeout = Duration::from_secs(5);
    let mut stream = TcpStream::connect_timeout(&address, timeout)
        .map_err(|e| format!("cannot connect to {address}: {e}"))?;
    stream
        .set_read_timeout(Some(timeout))
        .and_then(|()| stream.set_write_timeout(Some(timeout)))
        .and_then(|()| stream.write_all(b"GET /healthz HTTP/1.0\r\nHost: localhost\r\n\r\n"))
        .map_err(|e| format!("cannot send to {address}: {e}"))?;
    let mut head = [0; 12];
    stream
        .read_exact(&mut head)
        .map_err(|e| format!("no answer from {address}: {e}"))?;
    Ok(head.starts_with(b"HTTP/1.") && &head[8..12] == b" 200")
}

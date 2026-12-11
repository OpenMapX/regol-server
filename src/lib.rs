pub mod builder;
pub mod config;
pub mod interpreter;
pub mod library;
pub mod overpass_json;

use axum::{
    Router,
    http::{HeaderName, HeaderValue, StatusCode},
    middleware::map_response,
    response::Response,
};

/// This server's version.
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
/// The locked regol version, with the short git revision for a fork pin.
pub const REGOL_VERSION: &str = env!("REGOL_VERSION");

/// Every response names the engine, so that the OpenMapX client can tell a
/// regol-server 400 from an Overpass one.
pub const ENGINE_HEADER: HeaderName = HeaderName::from_static("x-osm-query-engine");
pub const ENGINE: &str = "regol-server";

/// The Overpass `generator` value.
pub fn generator() -> String {
    format!("regol-server {SERVER_VERSION} (regol {REGOL_VERSION})")
}

/// All routes, including the fallback, with the engine header.
pub fn router(interpreter: interpreter::Interpreter) -> Router {
    interpreter
        .routes()
        .fallback(|| async { (StatusCode::NOT_FOUND, "Not found\n") })
        .layer(map_response(engine_header))
}

async fn engine_header(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(ENGINE_HEADER, HeaderValue::from_static(ENGINE));
    response
}

pub mod config;
pub mod overpass_json;

/// This server's version.
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
/// The locked regol version, with the short git revision for a fork pin.
pub const REGOL_VERSION: &str = env!("REGOL_VERSION");

/// The Overpass `generator` value.
pub fn generator() -> String {
    format!("regol-server {SERVER_VERSION} (regol {REGOL_VERSION})")
}

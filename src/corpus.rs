//! `corpus <file>`: run every query of a corpus against the fixture GOL.

use std::{
    path::Path,
    time::{Duration, Instant},
};

use serde::Deserialize;

use crate::{
    interpreter::{self, Deadline, Outcome},
    library::{Served, open_gol},
};

/// The fixture GOL baked into the image.
pub const FIXTURE_GOL: &str = "/usr/share/regol/fixture.gol";
/// Overrides [`FIXTURE_GOL`], for tests.
pub const FIXTURE_GOL_ENV: &str = "REGOL_FIXTURE_GOL";

/// A corpus entry. Other fields, such as `caller`, are ignored.
#[derive(Deserialize)]
pub struct Entry {
    pub id: String,
    pub ql: String,
}

/// The entries that answered with a 400, a remark or another error, with the reason.
pub fn check(gol: &Path, entries: &[Entry]) -> Result<Vec<(String, String)>, String> {
    let served = Served {
        library: open_gol(gol)?,
        gol: gol.display().to_string(),
        timestamp_osm_base: "fixture".into(),
        timestamp_from_mtime: false,
    };
    let pool = rayon::ThreadPoolBuilder::new()
        .build()
        .map_err(|e| e.to_string())?;
    let mut failures = Vec::new();
    for entry in entries {
        let failure = match interpreter::compile(&entry.ql) {
            Err(message) => Some(format!("400 {message}")),
            Ok(request) => {
                let timeout = request
                    .timeout()
                    .map_or(interpreter::DEFAULT_TIMEOUT, Duration::from_secs);
                let deadline = Deadline::new(Instant::now(), timeout);
                match interpreter::run(&served, request, &deadline, &pool) {
                    Outcome::Elements(_) => None,
                    Outcome::Remark { remark, .. } => Some(format!("remark {remark}")),
                    Outcome::Refused(message) => Some(format!("400 {message}")),
                    Outcome::Failed(message) => Some(format!("400 internal: {message}")),
                    Outcome::Cancelled => Some("cancelled".into()),
                }
            }
        };
        if let Some(reason) = failure {
            failures.push((entry.id.clone(), reason));
        }
    }
    Ok(failures)
}

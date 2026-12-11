//! `corpus <file>`: run every query of a corpus against the fixture GOL.

use std::{
    collections::BTreeMap,
    path::Path,
    time::{Duration, Instant},
};

use serde::Deserialize;

use crate::{
    config,
    interpreter::{self, Deadline, Outcome},
    library::{Served, open_gol},
};

/// The fixture GOL baked into the image.
pub const FIXTURE_GOL: &str = "/usr/share/regol/fixture.gol";
/// Overrides [`FIXTURE_GOL`], for tests.
pub const FIXTURE_GOL_ENV: &str = "REGOL_FIXTURE_GOL";
/// The image's copy of `corpus/expectations.json`, for `corpus --expectations`.
/// It is never applied by default.
pub const EXPECTATIONS: &str = "/usr/share/regol/corpus-expectations.json";

/// A corpus entry. Other fields, such as `caller`, are ignored.
#[derive(Deserialize)]
pub struct Entry {
    pub id: String,
    pub ql: String,
}

/// What an entry must return on the fixture GOL, keyed by entry ID in
/// `corpus/expectations.json`. Entries without one only need to answer.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Expectation {
    #[serde(default)]
    pub min_elements: usize,
}

pub type Expectations = BTreeMap<String, Expectation>;

/// The entries that answered with a 400, a remark, another error or too few
/// elements, with the reason.
pub fn check(
    gol: &Path,
    entries: &[Entry],
    expectations: &Expectations,
) -> Result<Vec<(String, String)>, String> {
    if entries.is_empty() {
        return Err("the corpus is empty".into());
    }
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
                // Capped like the server's `[timeout:…]`, at the largest cap it accepts.
                let timeout = request
                    .timeout()
                    .map_or(interpreter::DEFAULT_TIMEOUT, Duration::from_secs)
                    .min(Duration::from_secs(config::MAX_TIMEOUT_SECONDS));
                let deadline = Deadline::new(Instant::now(), timeout);
                match interpreter::run(&served, request, &deadline, &pool) {
                    Outcome::Elements(body) => {
                        let minimum = expectations
                            .get(&entry.id)
                            .map_or(0, |expectation| expectation.min_elements);
                        match element_count(&body) {
                            Ok(count) if count >= minimum => None,
                            Ok(count) => Some(format!(
                                "{count} elements, fewer than the expected {minimum}"
                            )),
                            Err(message) => Some(format!("unreadable answer: {message}")),
                        }
                    }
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

fn element_count(body: &[u8]) -> Result<usize, String> {
    #[derive(Deserialize)]
    struct Answer {
        elements: Vec<serde::de::IgnoredAny>,
    }
    serde_json::from_slice::<Answer>(body)
        .map(|answer| answer.elements.len())
        .map_err(|e| e.to_string())
}

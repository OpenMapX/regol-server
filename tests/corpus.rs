mod common;

use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
};

use serde_json::Value;

/// Corpus entries that the pinned regol cannot run yet, with the exact failure.
/// The test fails when one of them starts to pass, so the list stays current.
///
/// `poi-preset-empty` is the defensive empty union `(\n);` that
/// `buildPresetQuery({})` emits. Overpass answers it with no elements; regol's
/// compiler refuses an empty union.
const KNOWN_GAPS: &[(&str, &str)] = &[(
    "poi-preset-empty",
    "400 line 2: static error: A union needs at least one selection.",
)];

fn corpus(file: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_regol-server"))
        .arg("corpus")
        .arg(file)
        .env("REGOL_FIXTURE_GOL", common::fixture_path())
        .output()
        .unwrap()
}

fn committed_corpus() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("corpus/openmapx.json")
}

fn failures(output: &Output) -> Vec<String> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix("FAIL "))
        .map(str::to_owned)
        .collect()
}

#[test]
fn corpus_all_pass() {
    let output = corpus(&committed_corpus());
    let expected: Vec<String> = KNOWN_GAPS
        .iter()
        .map(|(id, reason)| format!("{id}: {reason}"))
        .collect();
    assert_eq!(
        failures(&output),
        expected,
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(output.status.success(), expected.is_empty());
}

#[test]
fn corpus_reports_failures() {
    let mut entries: Vec<Value> =
        serde_json::from_slice(&std::fs::read(committed_corpus()).unwrap()).unwrap();
    entries.retain(|entry| KNOWN_GAPS.iter().all(|(id, _)| entry["id"] != *id));
    let passing = entries.len();
    entries.push(serde_json::json!({ "id": "bare-id", "caller": "test", "ql": "node(1);out;" }));
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), serde_json::to_vec(&entries).unwrap()).unwrap();

    let output = corpus(file.path());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!output.status.success(), "{stdout}");
    let failures = failures(&output);
    assert_eq!(failures.len(), 1, "{stdout}");
    assert!(
        failures[0].starts_with("bare-id: 400 line 1: static error: "),
        "{stdout}"
    );
    assert!(stdout.contains(&format!(
        "{passing} of {} corpus entries passed",
        passing + 1
    )));
}

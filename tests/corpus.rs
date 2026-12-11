mod common;

use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
};

use serde_json::Value;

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
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(failures(&output).is_empty(), "{stdout}");
    assert!(output.status.success(), "{stdout}");
}

#[test]
fn corpus_reports_failures() {
    let mut entries: Vec<Value> =
        serde_json::from_slice(&std::fs::read(committed_corpus()).unwrap()).unwrap();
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

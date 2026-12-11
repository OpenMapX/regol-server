mod common;

use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
};

use serde_json::Value;

fn corpus(file: &Path) -> Output {
    corpus_with(file, &committed("corpus/expectations.json"))
}

fn corpus_with(file: &Path, expectations: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_regol-server"))
        .arg("corpus")
        .arg(file)
        .arg("--expectations")
        .arg(expectations)
        .env("REGOL_FIXTURE_GOL", common::fixture_path())
        .output()
        .unwrap()
}

fn committed(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(path)
}

fn committed_corpus() -> PathBuf {
    committed("corpus/openmapx.json")
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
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

#[test]
fn every_corpus_entry_has_an_expectation() {
    let corpus = read_json(&committed_corpus());
    let expectations = read_json(&committed("corpus/expectations.json"));
    let ids: Vec<&str> = corpus
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_str().unwrap())
        .collect();
    let mut expected: Vec<&str> = expectations
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let mut sorted = ids.clone();
    sorted.sort_unstable();
    expected.sort_unstable();
    assert_eq!(
        sorted, expected,
        "corpus/expectations.json must cover the corpus"
    );
}

#[test]
fn too_few_elements_fail() {
    let mut expectations = read_json(&committed("corpus/expectations.json"));
    let minimum = expectations["poi-category"]["minElements"]
        .as_u64()
        .unwrap();
    assert!(minimum > 0);
    expectations["poi-category"]["minElements"] = Value::from(minimum + 1);
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), serde_json::to_vec(&expectations).unwrap()).unwrap();

    let output = corpus_with(&committed_corpus(), file.path());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!output.status.success(), "{stdout}");
    assert_eq!(
        failures(&output),
        [format!(
            "poi-category: {minimum} elements, fewer than the expected {}",
            minimum + 1
        )],
        "{stdout}"
    );
}

#[test]
fn without_expectations_an_answer_is_enough() {
    let empty = serde_json::json!([{
        "id": "poi-category",
        "ql": "[out:json];node[amenity=no_such_amenity](51.16,6.60,51.24,6.80);out;"
    }]);
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), serde_json::to_vec(&empty).unwrap()).unwrap();

    let without = Command::new(env!("CARGO_BIN_EXE_regol-server"))
        .arg("corpus")
        .arg(file.path())
        .env("REGOL_FIXTURE_GOL", common::fixture_path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&without.stdout);
    assert!(without.status.success(), "{stdout}");
    assert!(stdout.contains("1 of 1 corpus entries passed"), "{stdout}");

    // The same entry ID with the committed expectations needs its elements.
    let with = corpus(file.path());
    assert!(!with.status.success());
    assert_eq!(
        failures(&with),
        [format!(
            "poi-category: 0 elements, fewer than the expected {}",
            read_json(&committed("corpus/expectations.json"))["poi-category"]["minElements"]
        )]
    );
}

#[test]
fn empty_corpus_fails() {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), b"[]").unwrap();
    let output = corpus(file.path());
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("corpus is empty"));
}

#[test]
fn fixture_cache_tracks_content_and_build_options() {
    let key = common::fixture_key(b"abc", "options");
    assert_ne!(key, common::fixture_key(b"abd", "options"));
    assert_ne!(key, common::fixture_key(b"abc", "changed"));
}

#[test]
fn ordered_corpus_goldens() {
    use regol_server::{
        corpus::Entry,
        interpreter::{self, Deadline, Outcome},
    };
    use sha2::{Digest, Sha256};
    use std::time::Instant;

    let entries: Vec<Entry> =
        serde_json::from_slice(&std::fs::read(committed_corpus()).unwrap()).unwrap();
    assert!(!entries.is_empty());
    let pool = rayon::ThreadPoolBuilder::new().build().unwrap();
    let served = common::served(common::fixture());
    let mut goldens = serde_json::Map::new();
    for entry in entries {
        let request = interpreter::compile(&entry.ql).unwrap();
        let deadline = Deadline::new(Instant::now(), interpreter::DEFAULT_TIMEOUT);
        let Outcome::Elements(bytes) = interpreter::run(&served, request, &deadline, &pool) else {
            panic!("{} failed", entry.id);
        };
        // Value canonicalizes object keys but keeps element, vertex and member order.
        let answer: Value = serde_json::from_slice(&bytes).unwrap();
        let elements = answer["elements"].as_array().unwrap();
        let hash = Sha256::digest(serde_json::to_vec(elements).unwrap());
        assert!(
            goldens
                .insert(
                    entry.id,
                    serde_json::json!({
                        "count": elements.len(), "sha256": format!("{hash:x}")
                    })
                )
                .is_none()
        );
    }
    let path = committed("tests/golden/corpus.json");
    let actual = Value::Object(goldens);
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, serde_json::to_string_pretty(&actual).unwrap() + "\n").unwrap();
    }
    assert_eq!(actual, read_json(&path));
}

#[test]
fn winter_sports_areas_have_way_and_relation_geometry() {
    use regol_server::{
        interpreter::{self, Deadline, Outcome},
        library::open_gol,
    };
    let entries = read_json(&committed_corpus());
    let area = entries
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == "winter-sports-areas")
        .unwrap();
    let request = interpreter::compile(area["ql"].as_str().unwrap()).unwrap();
    let deadline = Deadline::new(std::time::Instant::now(), interpreter::DEFAULT_TIMEOUT);
    let pool = rayon::ThreadPoolBuilder::new().build().unwrap();
    let served = common::served(open_gol(common::edges_path()).unwrap());
    let Outcome::Elements(bytes) = interpreter::run(&served, request, &deadline, &pool) else {
        panic!("winter areas failed")
    };
    let answer: Value = serde_json::from_slice(&bytes).unwrap();
    let elements = answer["elements"].as_array().unwrap();
    assert_eq!(elements.len(), 2);
    assert_eq!(elements[0]["id"], 10);
    assert_eq!(elements[1]["id"], 20);
    assert_eq!(elements[0]["nodes"], serde_json::json!([1, 2, 3, 1]));
    assert_eq!(elements[0]["geometry"].as_array().unwrap().len(), 4);
    assert_eq!(
        elements[1]["members"][0]["geometry"],
        elements[0]["geometry"]
    );
}

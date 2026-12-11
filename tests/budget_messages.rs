//! regol-overpass reports its budgets only as message text. This test reads
//! the pinned regol-overpass source and checks how each budget-like message is
//! classified, so that a pin bump that adds or rewords one fails here.

use std::{collections::BTreeSet, path::PathBuf, process::Command};

use regol_server::interpreter::is_budget_error;

/// Messages that report a data-dependent budget: a 200 with the budget remark.
const BUDGETS: &[&str] = &[
    "${}: intermediate feature limit reached. Narrow the set or use a smaller bounding box.",
    "${}: reference vertex limit reached.",
    "Counting exceeds the deduplication memory budget. Narrow the selectors or use a smaller bounding box.",
    "Foreach exceeds the intermediate feature budget. Narrow the input sets.",
    "Foreach exceeds the work budget. Narrow the input sets or reduce the radius.",
    "Intermediate sets exceed the query memory budget. Narrow the selectors or use a smaller bounding box.",
    "Named-area lookups exceed the probe budget. Use fewer or more specific names.",
    "Reference vertex limit reached. Narrow the set or its bounds.",
    "Reference vertex limit reached. Narrow the set or use a smaller bounding box.",
    "This name exceeds the named-area lookup limit.",
    // A test's fragment of the probe budget message.
    "exceed the probe budget",
    "polar band exceeds the reference vertex limit",
    "polar polygon exceeds the reference vertex limit",
    "wide polygon exceeds the reference vertex limit",
];

/// Limits on the query's shape, configuration errors and test fragments: not budgets.
const OTHERS: &[&str] = &[
    "An Overpass selection exceeds the search window limit.",
    "Foreach block nesting limit reached.",
    "Foreach comparison limit reached.",
    "Foreach condition nesting limit reached.",
    "Foreach statement limit reached.",
    "Per-feature condition limit reached.",
    "Per-feature condition nesting limit reached.",
    "Set block nesting limit reached.",
];

fn regol_overpass_src() -> PathBuf {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let output = Command::new(cargo)
        .args(["metadata", "--format-version", "1", "--locked", "--offline"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let manifest = metadata["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|package| package["name"] == "regol-overpass")
        .and_then(|package| package["manifest_path"].as_str())
        .expect("regol-overpass in cargo metadata");
    PathBuf::from(manifest).parent().unwrap().join("src")
}

/// The string literals of a Rust file, roughly: comments and char literals are skipped.
fn literals(source: &str) -> Vec<String> {
    let chars: Vec<char> = source.chars().collect();
    let mut found = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '/' if chars.get(i + 1) == Some(&'/') => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '\'' => {
                // A char literal such as '"' or '\"'; a lifetime has no closing quote.
                if chars.get(i + 1) == Some(&'\\') && chars.get(i + 3) == Some(&'\'') {
                    i += 3;
                } else if chars.get(i + 2) == Some(&'\'') {
                    i += 2;
                }
            }
            '"' => {
                let mut literal = String::new();
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    if chars[i] == '\\' {
                        i += 1;
                        if chars.get(i) == Some(&'\n') {
                            // A line continuation skips the next line's indentation.
                            while chars.get(i + 1).is_some_and(|c| c.is_whitespace()) {
                                i += 1;
                            }
                            i += 1;
                            continue;
                        }
                    }
                    literal.push(chars[i]);
                    i += 1;
                }
                found.push(literal);
            }
            _ => {}
        }
        i += 1;
    }
    found
}

fn budget_like(literal: &str) -> bool {
    let lower = literal.to_lowercase();
    (lower.contains("limit") || lower.contains("budget"))
        && (lower.contains("exceed") || lower.contains("reached"))
}

#[test]
fn pinned_budget_messages_are_classified() {
    let src = regol_overpass_src();
    let mut found = BTreeSet::new();
    let mut stack = vec![src.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let source = std::fs::read_to_string(&path).unwrap();
                found.extend(literals(&source).into_iter().filter(|l| budget_like(l)));
            }
        }
    }
    let known: BTreeSet<String> = BUDGETS
        .iter()
        .chain(OTHERS)
        .map(|s| s.to_string())
        .collect();
    let new: Vec<_> = found.difference(&known).collect();
    let gone: Vec<_> = known.difference(&found).collect();
    assert!(
        new.is_empty() && gone.is_empty(),
        "regol-overpass in {} changed its limit messages. Classify each in this test and in \
         BUDGET_MESSAGES.\nnew: {new:#?}\ngone: {gone:#?}",
        src.display()
    );
    // regol's own budgets, `Error::Limit`, reach regol-overpass's messages as text.
    let limit = regol::Error::Limit("way coordinates").to_string();
    assert!(is_budget_error(&format!("$set1: {limit}")), "{limit}");
    for message in BUDGETS {
        assert!(is_budget_error(message), "not a budget: {message}");
    }
    for message in OTHERS {
        assert!(!is_budget_error(message), "a budget: {message}");
    }
}

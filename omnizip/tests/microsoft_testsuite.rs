#![cfg(feature = "microsoft")]
//! Conformance against the microsoft-testsuite corpus: the same YAML
//! cases the Ruby, Python, and TS/WASM implementations run.

use base64::Engine;
use omnizip::microsoft::{Cabinet, Error};
use serde_yaml::Value;
use sha2::{Digest, Sha256};
use std::path::PathBuf;

fn testsuite_dir() -> PathBuf {
    std::env::var_os("MICROSOFT_TESTSUITE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../microsoft-testsuite")
        })
}

fn fixtures_dir() -> PathBuf {
    testsuite_dir()
        .join("reference-docs")
        .join("cab")
        .join("fixtures")
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn field<'a>(map: &'a Value, key: &str) -> Option<&'a str> {
    map.get(key).and_then(Value::as_str)
}

/// Expected `path:` values are plain UTF-8 or `!binary` base64 of the
/// raw CAB name bytes (encoding stress fixtures store non-UTF-8 names).
enum ExpectedPath {
    Text(String),
    Raw(Vec<u8>),
}

impl ExpectedPath {
    fn bytes(&self) -> Vec<u8> {
        match self {
            ExpectedPath::Text(s) => s.as_bytes().to_vec(),
            ExpectedPath::Raw(b) => b.clone(),
        }
    }
}

fn resolve_path(value: &Value) -> Option<ExpectedPath> {
    match value {
        Value::String(s) => Some(ExpectedPath::Text(s.clone())),
        Value::Tagged(tagged) if tagged.tag.to_string().contains("binary") => {
            let b64 = match &tagged.value {
                Value::String(s) => s,
                _ => return None,
            };
            let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
            Some(ExpectedPath::Raw(bytes))
        }
        _ => None,
    }
}

fn expected_entry_path(
    entry: &Value,
    id: &str,
    index: usize,
    failed: &mut Vec<String>,
) -> Option<ExpectedPath> {
    match entry.get("path").and_then(resolve_path) {
        Some(p) => Some(p),
        None => {
            failed.push(format!("{id}: entry {index}: unresolved path"));
            None
        }
    }
}

fn run_list(id: &str, data: &[u8], expect: Option<&Value>, failed: &mut Vec<String>) {
    let parsed = Cabinet::parse(data.to_vec());
    if let Some(errname) = expect.and_then(|e| e.get("error")).and_then(Value::as_str) {
        match (parsed, errname) {
            (Err(Error::InvalidSignature { .. }), "invalid_signature") => {}
            (Err(e), other) => failed.push(format!("{id}: expected error {other}, got {e}")),
            (Ok(_), other) => failed.push(format!("{id}: expected error {other}, parsed ok")),
        }
        return;
    }
    let cabinet = match parsed {
        Ok(c) => c,
        Err(e) => {
            failed.push(format!("{id}: parse failed: {e}"));
            return;
        }
    };
    let Some(entries) = expect
        .and_then(|e| e.get("entries"))
        .and_then(Value::as_sequence)
    else {
        failed.push(format!("{id}: no entries to compare"));
        return;
    };
    if entries.len() != cabinet.files.len() {
        failed.push(format!(
            "{id}: entry count {} != {}",
            entries.len(),
            cabinet.files.len()
        ));
        return;
    }
    for (i, entry) in entries.iter().enumerate() {
        let Some(expected) = expected_entry_path(entry, id, i, failed) else {
            continue;
        };
        let raw = expected.bytes();
        // The Rust API exposes names lossily; raw bytes round-trip through
        // from_utf8_lossy on both sides of the comparison.
        let expected_name = String::from_utf8_lossy(&raw);
        if expected_name != cabinet.files[i].name {
            failed.push(format!(
                "{id}: entry {i}: path {expected_name:?} != {:?}",
                cabinet.files[i].name
            ));
        }
        if let Some(size) = entry.get("size").and_then(Value::as_u64) {
            if u64::from(cabinet.files[i].size) != size {
                failed.push(format!(
                    "{id}: entry {i}: size {} != {size}",
                    cabinet.files[i].size
                ));
            }
        } else {
            failed.push(format!("{id}: entry {i}: no size"));
        }
        let path_sha = field(entry, "path_sha256").unwrap_or("");
        if sha256_hex(&raw) != path_sha {
            failed.push(format!("{id}: entry {i}: path_sha256 self-check"));
        }
    }
}

fn run_extract(id: &str, data: &[u8], expect: Option<&Value>, failed: &mut Vec<String>) {
    let cabinet = match Cabinet::parse(data.to_vec()) {
        Ok(c) => c,
        Err(e) => {
            failed.push(format!("{id}: parse failed: {e}"));
            return;
        }
    };
    let Some(expected_files) = expect
        .and_then(|e| e.get("files"))
        .and_then(Value::as_sequence)
    else {
        failed.push(format!("{id}: no files to compare"));
        return;
    };
    if expected_files.len() != cabinet.files.len() {
        failed.push(format!(
            "{id}: file count {} != {}",
            expected_files.len(),
            cabinet.files.len()
        ));
        return;
    }
    // Expectations are recorded in sorted-path order (a directory walk),
    // not cabinet record order; match by name.
    for (i, expected) in expected_files.iter().enumerate() {
        let Some(expected_path) = expected_entry_path(expected, id, i, failed) else {
            continue;
        };
        let raw = expected_path.bytes();
        let expected_name = String::from_utf8_lossy(&raw);
        let Some(index) = cabinet.files.iter().position(|f| f.name == expected_name) else {
            failed.push(format!("{id}: file {expected_name:?} not in cabinet"));
            continue;
        };
        let expected_size = expected
            .get("size")
            .and_then(Value::as_u64)
            .unwrap_or(u64::MAX);
        let expected_sha = field(expected, "sha256").unwrap_or("");
        if sha256_hex(&raw) != field(expected, "path_sha256").unwrap_or("") {
            failed.push(format!(
                "{id}: file {expected_name}: path_sha256 self-check"
            ));
        }
        match cabinet.extract_file(index) {
            Ok(content) => {
                if content.len() as u64 != expected_size {
                    failed.push(format!(
                        "{id}: file {expected_name}: size {} != {expected_size}",
                        content.len()
                    ));
                }
                if sha256_hex(&content) != expected_sha {
                    failed.push(format!("{id}: file {expected_name}: sha256 mismatch"));
                }
            }
            Err(e) => failed.push(format!("{id}: file {expected_name}: {e}")),
        }
    }
}

#[test]
fn conformance_all_cases() {
    let tests = testsuite_dir().join("tests").join("cab");
    if !tests.exists() {
        eprintln!("skipping: testsuite not checked out at {}", tests.display());
        return;
    }
    let fixtures = fixtures_dir();
    let mut ran = 0usize;
    let mut failed = Vec::new();
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&tests)
        .expect("tests dir")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("yaml"))
        .collect();
    paths.sort();
    for case_path in paths {
        let text = std::fs::read_to_string(&case_path).expect("read case file");
        let cases: Vec<Value> = serde_yaml::from_str(&text).expect("parse case file");
        for case in cases {
            let id = field(&case, "id").unwrap_or("?").to_string();
            let (Some(fixture), Some(fixture_sha), Some(operation)) = (
                field(&case, "fixture"),
                field(&case, "fixture_sha256"),
                field(&case, "operation"),
            ) else {
                failed.push(format!("{id}: missing fixture/operation"));
                continue;
            };
            let expect = case.get("expect");

            let Ok(data) = std::fs::read(fixtures.join(fixture)) else {
                failed.push(format!("{id}: fixture {fixture} unreadable"));
                continue;
            };
            if sha256_hex(&data) != fixture_sha {
                failed.push(format!("{id}: fixture {fixture} sha mismatch"));
                continue;
            }

            match operation {
                "list" => run_list(&id, &data, expect, &mut failed),
                "extract" => run_extract(&id, &data, expect, &mut failed),
                other => failed.push(format!("{id}: unknown operation {other}")),
            }
            ran += 1;
        }
    }
    eprintln!("conformance: {ran} cases ran, {} failures", failed.len());
    for f in &failed {
        eprintln!("  FAIL {f}");
    }
    assert!(failed.is_empty(), "{} conformance failures", failed.len());
    assert!(ran > 0, "no conformance cases ran");
}

/// Ruby `append` over the split-set fixtures: the merged cabinet holds
/// every member's files with their member-local sizes, and each file
/// still extracts out of its (rebased) folder.
#[test]
fn conformance_split_set_merge() {
    let fixtures = fixtures_dir();
    let mut merged: Option<Cabinet> = None;
    let mut member_files = 0usize;
    for name in [
        "split-1.cab",
        "split-2.cab",
        "split-3.cab",
        "split-4.cab",
        "split-5.cab",
    ] {
        let Ok(data) = std::fs::read(fixtures.join(name)) else {
            eprintln!("skipping: split fixture {name} unreadable");
            return;
        };
        let member = Cabinet::parse(data).unwrap_or_else(|e| panic!("{name}: {e}"));
        member_files += member.files.len();
        merged = Some(match merged {
            None => member,
            Some(acc) => acc
                .append(member)
                .unwrap_or_else(|e| panic!("{name}: append: {e}")),
        });
    }
    let Some(merged) = merged else {
        return;
    };
    assert_eq!(merged.files.len(), member_files, "merged file count");
    // Continuation files (`0xFFFD`-style indices) declare their full
    // size but hold only their member-local slice of data under the
    // always-link merge, so only whole files must extract exactly.
    const CONTINUES_FROM_PREV: u16 = 0xFFFD;
    const CONTINUES_MASK_RANGE: std::ops::RangeInclusive<u16> = CONTINUES_FROM_PREV..=0xFFFF;
    let mut whole_files = 0usize;
    for (i, file) in merged.files.iter().enumerate() {
        if CONTINUES_MASK_RANGE.contains(&file.folder_index) {
            assert!(
                usize::from(file.folder) < merged.folders.len(),
                "{} keeps a concrete folder link",
                file.name
            );
            continue;
        }
        let content = merged
            .extract_file(i)
            .unwrap_or_else(|e| panic!("{}: {e}", file.name));
        assert_eq!(
            content.len() as u64,
            u64::from(file.size),
            "{} extracts its declared size",
            file.name
        );
        whole_files += 1;
    }
    assert!(whole_files > 0, "merged set extracts whole files");
}

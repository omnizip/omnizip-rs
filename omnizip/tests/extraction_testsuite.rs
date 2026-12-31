#![cfg(feature = "extraction")]
//! Conformance against the extraction-testsuite corpus: the same YAML
//! cases the Ruby, Python, and TS/WASM implementations run.

use omnizip::extraction::walker::extract_once;
use serde_yaml::Value;
use sha2::{Digest, Sha256};
use std::path::PathBuf;

fn testsuite_dir() -> PathBuf {
    std::env::var_os("EXTRACTION_TESTSUITE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../extraction-testsuite")
        })
}

fn fixtures_dir() -> PathBuf {
    testsuite_dir()
        .join("reference-docs")
        .join("archives")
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

/// Expected `path:` values are plain UTF-8 or `!binary` base64 of raw
/// name bytes (encoding stress fixtures store non-UTF-8 names).
fn resolve_path(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Tagged(tagged) if tagged.tag.to_string().contains("binary") => {
            let b64 = match &tagged.value {
                Value::String(s) => s,
                _ => return None,
            };
            // Non-UTF-8 names cannot be represented in the String-based
            // walker output; the lossy view is what is comparable.
            let bytes = base64_decode(b64)?;
            Some(String::from_utf8_lossy(&bytes).into_owned())
        }
        _ => None,
    }
}

fn base64_decode(b64: &str) -> Option<Vec<u8>> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut buf = 0u32;
    let mut bits = 0u32;
    let mut out = Vec::new();
    for b in b64.bytes() {
        if b == b'\n' || b == b'\r' {
            continue;
        }
        let v = ALPHABET.iter().position(|&a| a == b)? as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

fn run_extract_case(
    id: &str,
    fixture: &str,
    data: &[u8],
    expect: Option<&Value>,
    failed: &mut Vec<String>,
) {
    let mut out = Vec::new();
    let result = extract_once(data, fixture, 0, &mut out);
    if let Some(errname) = expect.and_then(|e| e.get("error")).and_then(Value::as_str) {
        match (result, errname) {
            (Err(_), "extraction_failed") => {}
            (Err(e), other) => failed.push(format!("{id}: expected error {other}, got: {e}")),
            (Ok(()), other) => failed.push(format!("{id}: expected error {other}, extracted ok")),
        }
        return;
    }
    if let Err(e) = result {
        failed.push(format!("{id}: {e}"));
        return;
    }
    let Some(expected_files) = expect
        .and_then(|e| e.get("files"))
        .and_then(Value::as_sequence)
    else {
        failed.push(format!("{id}: no expected files"));
        return;
    };
    let mut expected: Vec<(String, u64, String)> = expected_files
        .iter()
        .filter_map(|e| {
            let path = resolve_path(e.get("path")?)?;
            let size = e.get("size").and_then(Value::as_u64)?;
            let sha = e.get("sha256").and_then(Value::as_str)?.to_string();
            Some((path, size, sha))
        })
        .collect();
    expected.sort_by(|a, b| a.0.cmp(&b.0));

    let mut actual: Vec<(String, Vec<u8>)> = out
        .into_iter()
        // The generator's Dir.glob (no DOTMATCH) never recorded
        // dotfiles; mirror that view.
        .filter(|f| !f.path.split('/').any(|seg| seg.starts_with('.')))
        .map(|f| (f.path, f.content))
        .collect();
    actual.sort_by(|a, b| a.0.cmp(&b.0));

    if actual.len() != expected.len() {
        let names = |v: &[(String, u64, String)]| {
            v.iter()
                .map(|(p, _, _)| p.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let actual_names = actual
            .iter()
            .map(|(p, _)| p.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        failed.push(format!(
            "{id}: file set mismatch: {} expected [{}], {} actual [{}]",
            expected.len(),
            names(&expected),
            actual.len(),
            actual_names
        ));
        return;
    }
    for ((path, content), (expected_path, expected_size, expected_sha)) in
        actual.iter().zip(expected.iter())
    {
        if path != expected_path {
            failed.push(format!("{id}: path {path:?} != {expected_path:?}"));
            continue;
        }
        if content.len() as u64 != *expected_size {
            failed.push(format!(
                "{id}: {path}: size {} != {expected_size}",
                content.len()
            ));
        }
        if sha256_hex(content) != *expected_sha {
            failed.push(format!("{id}: {path}: sha256 mismatch"));
        }
    }
}

/// Cases the walker cannot extract yet are tracked as test failures
/// directly: with omnizip 0.21.119 (BCJ2 sevenzip folders, old-format
/// cpio from omnizip-rs#759) there are no known gaps. Reintroduce an
/// explicit gap list only when a corpus case regresses on a missing
/// crate capability.

#[test]
fn conformance_all_extract_cases() {
    let tests = testsuite_dir().join("tests").join("archives");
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
            let (Some(fixture), Some(fixture_sha)) =
                (field(&case, "fixture"), field(&case, "fixture_sha256"))
            else {
                failed.push(format!("{id}: missing fixture"));
                continue;
            };
            let expect = case.get("expect");

            let Ok(data) = std::fs::read(fixtures.join(fixture)) else {
                failed.push(format!("{id}: fixture {fixture} unreadable"));
                continue;
            };
            if sha256_hex(&data) != fixture_sha.trim_matches('\'') {
                failed.push(format!("{id}: fixture {fixture} sha mismatch"));
                continue;
            }
            run_extract_case(&id, fixture, &data, expect, &mut failed);
            ran += 1;
        }
    }
    eprintln!(
        "conformance: {ran} extract cases ran, {} failed",
        failed.len()
    );
    for f in &failed {
        eprintln!("  FAIL {f}");
    }
    assert!(failed.is_empty(), "{} extract case failures", failed.len());
    assert!(ran > 0, "no extract cases ran");
}

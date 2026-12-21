#![cfg(feature = "ole")]
//! MSI database + compressed-cabinet extraction, checked against the
//! lessmsi NUnit corpus (the Ruby reader's own fixture). Skipped when
//! the corpus is not checked out.

use omnizip::ole::msi::MsiReader;
use std::path::PathBuf;

fn corpus_msi() -> Option<PathBuf> {
    std::env::var_os("OMNIZIP_MSI_CORPUS_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../omnizip/spec/fixtures/lessmsi")
                .canonicalize()
                .ok()
        })
        .map(|dir| dir.join("MsiInput").join("NUnit-2.5.2.9222.msi"))
        .filter(|p| p.exists())
}

#[test]
fn resolves_install_entries() {
    let Some(msi) = corpus_msi() else {
        eprintln!("skip: lessmsi corpus not found");
        return;
    };
    let reader = MsiReader::open(&msi).expect("open");
    let entries = reader.install_entries();

    assert_eq!(entries.len(), 296);
    let fit = entries
        .iter()
        .find(|e| e.path.ends_with("fit-license.txt"))
        .expect("fit-license.txt entry");
    assert_eq!(fit.size, 18_347);
    assert!(
        fit.path.starts_with("SourceDir/PFiles/NUnit 2.5.2"),
        "resolved path: {}",
        fit.path
    );
}

#[test]
fn extracts_embedded_cabinets() {
    let Some(msi) = corpus_msi() else {
        eprintln!("skip: lessmsi corpus not found");
        return;
    };
    let reader = MsiReader::open(&msi).expect("open");
    let out = std::env::temp_dir().join(format!("ozip-msi-extract-{}", std::process::id()));
    let written = reader.extract(&msi, &out).expect("extract");

    assert_eq!(written.len(), 296);
    let fit = out
        .join("SourceDir")
        .join("PFiles")
        .join("NUnit 2.5.2")
        .join("fit-license.txt");
    let data = std::fs::read(&fit).expect("fit-license.txt content");
    assert_eq!(data.len(), 18_347);

    std::fs::remove_dir_all(&out).ok();
}

#[test]
fn opens_large_compound_files_via_the_difat_chain() {
    // Apple's 40 MB MSI exceeds the 109 header DIFAT slots; without
    // following the extended DIFAT chain the FAT truncates and the
    // directory chain loops.
    let msi = std::env::var_os("OMNIZIP_MSI_CORPUS_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../omnizip/spec/fixtures/lessmsi")
                .canonicalize()
                .ok()
        })
        .map(|dir| dir.join("MsiInput").join("AppleMobileDeviceSupport64.msi"))
        .filter(|p| p.exists());
    let Some(msi) = msi else {
        eprintln!("skip: lessmsi corpus not found");
        return;
    };
    let reader = MsiReader::open(&msi).expect("open");
    let entries = reader.install_entries();
    assert_eq!(entries.len(), 499);
}

#[test]
fn extracts_key_aliases_when_requested() {
    let Some(msi) = corpus_msi() else {
        eprintln!("skip: lessmsi corpus not found");
        return;
    };
    let reader = MsiReader::open(&msi).expect("open");
    let entries = reader.install_entries();
    let entry = entries
        .iter()
        .find(|e| {
            let key = e.file_key.rsplit(['/', '\\']).next().unwrap_or(&e.file_key);
            let installed = e.path.rsplit('/').next().unwrap_or(&e.path);
            !key.is_empty() && !key.eq_ignore_ascii_case(installed)
        })
        .expect("an entry whose File key differs from its install name");
    let out = std::env::temp_dir().join(format!("ozip-msi-aliases-{}", std::process::id()));
    reader
        .extract_with_key_aliases(&msi, &out, true)
        .expect("extract with aliases");

    let installed = out.join(&entry.path);
    let key_name = entry
        .file_key
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(&entry.file_key);
    let alias = installed.parent().expect("installed parent").join(key_name);
    assert!(alias.exists(), "missing key alias {}", alias.display());
    assert_eq!(
        std::fs::read(&alias).expect("alias content"),
        std::fs::read(&installed).expect("installed content")
    );

    std::fs::remove_dir_all(&out).ok();
}

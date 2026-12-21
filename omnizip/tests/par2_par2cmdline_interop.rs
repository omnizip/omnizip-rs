#![cfg(all(feature = "crypto", feature = "par2"))]
//! Differential gate against the par2cmdline fixture corpus
//! (`testdata*.par2` + `test-*.data`) when the sibling Ruby checkout is
//! present.
use omnizip::par2::packet::{self, assemble_volumes, parse_packets};
use omnizip::par2::verify::{create, repair_file, verify_file, CreateOptions, FileStatus};
use std::path::{Path, PathBuf};

fn fixture_dir() -> Option<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../omnizip/spec/fixtures/par2cmdline/flatdata-par2files");
    dir.exists().then(|| dir.canonicalize().unwrap_or(dir))
}

fn fixture_volumes(dir: &Path) -> Vec<Vec<u8>> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            (name == "testdata.par2" || name.starts_with("testdata.vol")).then_some(name)
        })
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|n| std::fs::read(dir.join(n)).unwrap())
        .collect()
}

fn load_fixture_set(dir: &Path) -> omnizip::par2::RecoverySet {
    let vols = fixture_volumes(dir);
    let refs: Vec<&[u8]> = vols.iter().map(Vec::as_slice).collect();
    assemble_volumes(&refs).expect("assemble fixture set")
}

#[test]
fn fixture_set_parses_and_verifies() {
    let Some(dir) = fixture_dir() else {
        return;
    };
    let set = load_fixture_set(&dir);
    assert_eq!(set.block_size, 5376);
    assert_eq!(set.files.len(), 10);
    assert_eq!(set.recoverable_count, 10);
    assert_eq!(set.recovery.len(), 60);
    let index = std::fs::read(dir.join("testdata.par2")).unwrap();
    let packets = parse_packets(&index).unwrap();
    let main_body = packets
        .iter()
        .find(|p| &p.type_ == omnizip::par2::packet_type::MAIN)
        .expect("main packet")
        .body;
    assert_eq!(set.set_id, omnizip::crypto::md5(main_body));
    for f in &set.files {
        let data = std::fs::read(dir.join(&f.name)).unwrap();
        assert_eq!(f.length, data.len() as u64, "{}", f.name);
        assert_eq!(f.hash_full, omnizip::crypto::md5(&data), "{}", f.name);
        assert_eq!(
            f.hash16k,
            omnizip::crypto::md5(&data[..data.len().min(16384)]),
            "{}",
            f.name
        );
        assert_eq!(
            verify_file(f, Some(&data), set.block_size as usize),
            FileStatus::Ok,
            "{}",
            f.name
        );
    }
}

#[test]
fn fixture_repairs_missing_and_damaged_files() {
    let Some(dir) = fixture_dir() else {
        return;
    };
    let set = load_fixture_set(&dir);
    let bs = set.block_size as usize;
    let target_idx = set
        .files
        .iter()
        .position(|f| f.name == "test-0.data")
        .unwrap();
    let original = std::fs::read(dir.join("test-0.data")).unwrap();
    let mut others: Vec<(usize, Vec<u8>)> = Vec::new();
    for (i, f) in set.files.iter().enumerate() {
        if i != target_idx {
            others.push((i, std::fs::read(dir.join(&f.name)).unwrap()));
        }
    }
    let repaired = repair_file(&set, &set.files[target_idx], &[], &others).expect("repair test-0");
    assert_eq!(repaired, original, "test-0 repaired byte-identical");

    // Corrupt two slices of test-3.data (present in other_files).
    let idx3 = set
        .files
        .iter()
        .position(|f| f.name == "test-3.data")
        .unwrap();
    let orig3 = std::fs::read(dir.join("test-3.data")).unwrap();
    let mut damaged = orig3.clone();
    for b in damaged.iter_mut().skip(bs) {
        *b ^= 0x5A;
    }
    let mut others3: Vec<(usize, Vec<u8>)> =
        others.into_iter().filter(|(i, _)| *i != idx3).collect();
    // test-0 is still missing from others; provide its recovered bytes.
    let mut provided = false;
    for (i, data) in &mut others3 {
        if *i == target_idx {
            *data = repaired.clone();
            provided = true;
        }
    }
    if !provided {
        others3.push((target_idx, repaired.clone()));
    }
    let repaired3 = repair_file(&set, &set.files[idx3], &damaged, &others3).expect("repair test-3");
    assert_eq!(repaired3, orig3, "test-3 repaired byte-identical");
}

#[test]
fn fixture_creation_matches_par2cmdline_bytes() {
    let Some(dir) = fixture_dir() else {
        return;
    };
    let mut files = Vec::new();
    for i in 0..10 {
        let name = format!("test-{i}.data");
        files.push((name.clone(), std::fs::read(dir.join(&name)).unwrap()));
    }
    let created = create(
        &files,
        &CreateOptions {
            block_size: 5376,
            recovery_count: 3,
            set_id: [0; 16],
        },
    )
    .expect("create");

    let fixture_set = load_fixture_set(&dir);
    let our_packets = parse_packets(&created).unwrap();
    let our_set = packet::assemble(&our_packets).unwrap();
    assert_eq!(our_set.set_id, fixture_set.set_id);
    assert_eq!(our_set.files, fixture_set.files);

    // Compare critical packet bodies with the fixture index file.
    let index = std::fs::read(dir.join("testdata.par2")).unwrap();
    let index_packets = parse_packets(&index).unwrap();
    for ty in [
        omnizip::par2::packet_type::MAIN,
        omnizip::par2::packet_type::FILE_DESCRIPTION,
        omnizip::par2::packet_type::IFSC,
    ] {
        let fixture_bodies: Vec<Vec<u8>> = index_packets
            .iter()
            .filter(|p| &p.type_ == ty)
            .map(|p| p.body.to_vec())
            .collect();
        let our_bodies: Vec<Vec<u8>> = our_packets
            .iter()
            .filter(|p| &p.type_ == ty)
            .map(|p| p.body.to_vec())
            .collect();
        assert_eq!(our_bodies, fixture_bodies, "packet type {ty:?}");
    }

    // Recovery slices exponent 0..2 must match the fixture volumes.
    let vol0 = std::fs::read(dir.join("testdata.vol00+01.par2")).unwrap();
    let vol1 = std::fs::read(dir.join("testdata.vol01+02.par2")).unwrap();
    let mut fixture_rec: Vec<(u32, Vec<u8>)> = Vec::new();
    for data in [&vol0, &vol1] {
        for p in parse_packets(data).unwrap() {
            if &p.type_ == omnizip::par2::packet_type::RECOVERY {
                let e = u32::from_le_bytes(p.body[0..4].try_into().unwrap());
                fixture_rec.push((e, p.body.to_vec()));
            }
        }
    }
    let our_rec: Vec<(u32, Vec<u8>)> = our_packets
        .iter()
        .filter(|p| &p.type_ == omnizip::par2::packet_type::RECOVERY)
        .map(|p| {
            (
                u32::from_le_bytes(p.body[0..4].try_into().unwrap()),
                p.body.to_vec(),
            )
        })
        .collect();
    assert_eq!(our_rec, fixture_rec);
}

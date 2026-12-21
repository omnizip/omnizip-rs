#![cfg(feature = "microsoft")]
//! CHM conformance against the Ruby-parsed fixtures, with content
//! hashes cross-checked against 7-Zip's extraction of the same fixtures.

use omnizip::microsoft::chm::Chm;
use sha2::{Digest, Sha256};
use std::collections::HashMap;

fn fixture_dir() -> String {
    std::env::var("MICROSOFT_FIXTURES_DIR")
        .unwrap_or_else(|_| "../../omnizip/spec/omnizip/microsoft/fixtures".to_string())
}

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn check_fixture(file: &str, expected: &[(&str, usize, &str)]) {
    let path = format!("{}/chm/{file}", fixture_dir());
    let Ok(data) = std::fs::read(&path) else {
        eprintln!("skipping: fixture not readable at {path}");
        return;
    };
    let chm = Chm::parse(data).expect("parse CHM");
    assert_eq!(chm.version, 3);
    assert_eq!(chm.chunk_size, 4096);
    assert_eq!(chm.num_chunks, 1);
    assert_eq!(chm.system_files.len(), 6);

    let entries = chm.extract_all().expect("extract all");
    let mut actual: HashMap<String, (usize, String)> = HashMap::new();
    for (name, content) in entries {
        let name = name.trim_start_matches('/').to_string();
        actual.insert(name, (content.len(), sha256_hex(&content)));
    }
    assert_eq!(actual.len(), expected.len(), "{file}: entry count");
    for (name, size, hash) in expected {
        let (actual_size, actual_hash) = actual
            .get(*name)
            .unwrap_or_else(|| panic!("{file}: missing entry {name}"));
        assert_eq!(actual_size, size, "{file}: {name} size");
        assert_eq!(actual_hash, hash, "{file}: {name} hash");
    }

    let idx = chm.find("index.html").expect("index.html entry");
    let index = chm.extract_file(idx).expect("extract index.html");
    let expected_index = expected
        .iter()
        .find(|(name, _, _)| *name == "index.html")
        .expect("expected index.html");
    assert_eq!(index.len(), expected_index.1);
    assert_eq!(sha256_hex(&index), expected_index.2);
}

#[test]
fn chm_lua_manual_matches_reference() {
    check_fixture(
        "lua_5x2_reference_manual_r0x1_20141013.chm",
        &[
            (
                "#ITBITS",
                0,
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            ),
            (
                "#STRINGS",
                5462,
                "a26b5d41111606b10ae73745e5bf6b8a8f2a500886d0d107bca14ff9e0a1ba62",
            ),
            (
                "#SYSTEM",
                162,
                "daac972fbc5691eb04897ff7d25f9671d9f57442e49533946be6b573d08b745d",
            ),
            (
                "#TOPICS",
                6448,
                "b1c8edb1f8805fac8440da52707c0a86597d04eb2ff4a39bd6c42e30436fc59a",
            ),
            (
                "#URLSTR",
                13205,
                "c30e47c09c552fb70128960bd10c36af51e2f8e3eaf8085f315e4c9bf908e816",
            ),
            (
                "#URLTBL",
                4840,
                "0e81e6a3a8057f2627e21cb5acac7d9addb5d39c3446ff032801e2afaa5a6085",
            ),
            (
                "$OBJINST",
                2751,
                "6715341a64707a4102f3b4c56a3bb3be7955740e6c8ea99ba523e000a5e85faf",
            ),
            (
                "$WWKeywordLinks/BTree",
                26700,
                "77c5e596df2285a1c11f2cdf83a0840a0863afdbfd7244b3c4c62eb6699d3b01",
            ),
            (
                "$WWKeywordLinks/Data",
                5239,
                "48a6b4ed6a176fe1b3848458346b570591d7ff78dba56f8be980fc11904469d6",
            ),
            (
                "$WWKeywordLinks/Map",
                98,
                "10d59e50518069e40271fa41dc4026a4b8ca6025b8e3e923a95e8fe335b7083e",
            ),
            (
                "$WWKeywordLinks/Property",
                1,
                "6e340b9cffb37a989ca544e6bb780a2c78901d3fb33738768511a30617afa01d",
            ),
            (
                "_#_README_#_",
                136,
                "53b3eb09ffe06df11d1116c1a35833b1d2121f4a2f5721fb311c338e99c9c242",
            ),
            (
                "i.txt",
                112,
                "c1534499d5a5660bf70b9feae044e5f712ff6ed69472f0c7cf191ba47278a105",
            ),
            (
                "index.html",
                25174,
                "33ee272ed702430334f42369cf6160ce86b1640603211a36ff2174913c339034",
            ),
            (
                "index_p.hhc",
                61533,
                "984536571493317a2c50e1c7320ebe531f00e9c1575695b5c1baff12eee478c9",
            ),
            (
                "index_p.hhk",
                60705,
                "513fb87a98da80983c3f2572cbb05f2445f45b09ed1da60a11bd38fcbc9f1e1d",
            ),
            (
                "manual.html",
                307586,
                "45bb26cec52f515f2d582072349182660a17a915831728ec6cd3a10e5975fdbf",
            ),
            (
                "pg_files/logo.gif",
                4232,
                "9c3a3208ef05e12110f9b7b491cef676e650e4ebf3d36c4414268666bcc95d8a",
            ),
            (
                "pg_files/lua.css",
                1536,
                "4eb08ab0078cb6c134b748cfaf644d7b09b2bcb45d462fb523136bdffdf9df60",
            ),
            (
                "scrot_1411381369237.png",
                87313,
                "415bd584945f2bacb63c25cb868e0e33be409a559ea9e7f7814dcb98c8c2d537",
            ),
            (
                "scrot_1413208563084.png",
                142369,
                "08ecd5de0d7b27fc8b5c0db60f3ab0fb754011ab3a8fb941bcc7c95019ef5861",
            ),
            (
                "scrot_1413209004393.png",
                38831,
                "b645a9f7f28a83c6ac18dbf014fb4f92078a039d63d0db36183aad50ca59309a",
            ),
            (
                "toc_p.html",
                592,
                "47ee79883d07cbca47286e7bbf93af3d2eae41d1807a1b06e6304d1349057507",
            ),
            (
                "toc_r.html",
                25812,
                "9319dbccf1389280b47d83ea91017cd98867acb0ee4e86e728073ba92aa32a67",
            ),
        ],
    );
}

#[test]
fn chm_imlib2_doc_matches_reference() {
    check_fixture(
        "imlib2_doc_v1x1x1_r1x0_20171019.chm",
        &[
            (
                "#ITBITS",
                0,
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            ),
            (
                "#STRINGS",
                4544,
                "8fa9057687b81d462429f983cbeb156caef10c04f0c2aa948734c52e05dd0785",
            ),
            (
                "#SYSTEM",
                166,
                "614ae54762342ed655ae08165a48a2db733ecb311f8c031ae55aa2c67ebb50c8",
            ),
            (
                "#TOPICS",
                2624,
                "86aca1d3b49b57d785bb4db44a8bbdbad1f13bf71cc06748161acde9689f7cd0",
            ),
            (
                "#URLSTR",
                9185,
                "31d94857686a3e167ca1af9a8942c98d29a3aa4a04bbe7bcaed7c41b106f5bfa",
            ),
            (
                "#URLTBL",
                1968,
                "ab2bd9ff985084d62b02002418b91ff16296e7e88f8b46bbcf9f958628c038f0",
            ),
            (
                "$OBJINST",
                2751,
                "6715341a64707a4102f3b4c56a3bb3be7955740e6c8ea99ba523e000a5e85faf",
            ),
            (
                "$WWKeywordLinks/BTree",
                16460,
                "ba45665a9b12e49475989ca7fe810cb0f097566b69836c371083acd1a46be4ba",
            ),
            (
                "$WWKeywordLinks/Data",
                2132,
                "67770fd3f2cfe65f00919b64ad26b50579e185e66972e06ac6db985e660d4687",
            ),
            (
                "$WWKeywordLinks/Map",
                58,
                "d2597ad3a75f23db41e8eb783a9ef9628920b99b6774e21fe78572eabdd7e5fd",
            ),
            (
                "$WWKeywordLinks/Property",
                1,
                "6e340b9cffb37a989ca544e6bb780a2c78901d3fb33738768511a30617afa01d",
            ),
            (
                "_#_README_#_",
                136,
                "53b3eb09ffe06df11d1116c1a35833b1d2121f4a2f5721fb311c338e99c9c242",
            ),
            (
                "imlib2_8c.html",
                341878,
                "b5d3491b7cc3d73e04a04c8f8abdedc34858214f1a2a80abc341172149500ecd",
            ),
            (
                "index.html",
                38719,
                "b81bf94222e9ee56496e8f753689221ffe3afb30f1536608b778903250ddaabb",
            ),
            (
                "index_p.hhc",
                374,
                "ceee39f2ad14a430b60bfde9ef1d85e328adbc515dc705e4d68e767285e6ff91",
            ),
            (
                "index_p.hhk",
                30891,
                "2d4d956adc5aae9401aa76b9e7320ab43fff769ad570a2fdbd71ed9477935e0e",
            ),
            (
                "maim_1508342361473.png",
                229064,
                "e5dc14140fc30ffc7cbf62209a68acae431770f2da16452ddb9c4a3dbeb0500a",
            ),
            (
                "nfo.txt",
                48,
                "6626c6e0bbd2326e35683e283f6cf4860055ecb358d61b58615943bfb84b6b23",
            ),
            (
                "pg_files/_.gif",
                266,
                "e92332ee1478c367db7065119a33485d9151f39de1a9d5e89bcd09d8cfe297a3",
            ),
            (
                "pg_files/e.css",
                3373,
                "d9ff4bc24e813568e84fa23fd8c5113db661ebf3428729d4da55ab31d64f9450",
            ),
            (
                "pg_files/imlib2.png",
                6433,
                "c483d34a4d5887fe19f01d0eb0b96eb85c774b66bb0fa5875cf8cc6063bfacea",
            ),
            (
                "toc_p.html",
                474,
                "1914d5b3fda0b79b3c2906241ca4a93e4ce00316d3b176cbf55a4c60fadbfadf",
            ),
        ],
    );
}

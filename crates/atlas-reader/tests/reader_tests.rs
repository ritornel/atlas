#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::fs;

use atlas_format::AtlasFormatError;
use atlas_format::caps::MAX_CREDITS_EMIT;
use atlas_format::codec::{ObjectClass, ZstdDict, compress_blob, compress_shard, train_dict};
use atlas_format::dur_ds::{
    DUR_FLAG_TRUNCATED, DUR_SATURATED_DS, DurCellKey, DurEntry, encode_dur_cell, parse_uuid_bytes,
};
use atlas_format::envelope::{FLAG_DICT, FLAG_ZSTD, MerkleTree, encode_rma1_shard, leaf_hash};
use atlas_format::manifest::{BlobMeta, DictMeta, Manifest, NamespaceMeta};
use atlas_format::normalize::{
    barcode_title_hash, decode_discid, encode_discid, normalize_barcode, title_index_keys,
};
use atlas_format::registry::{NamespaceId, blob_rel_path, shard_id, shard_rel_path};
use atlas_format::shard::{
    OverflowStub, RecordKind, ShardRecord, encode_overflow_stub, encode_sorted_records,
};
use atlas_reader::fs_safe::{parse_local_archive_uri, validate_rel_segments};
use atlas_reader::{
    DiscIdInput, FolderQuery, IdentifyOptions, IdentifyStage, OfflineArchive, ReaderError,
    Stage4AutoAttachPolicy, decide_from_retrieval, identify_folder, render_album_card,
    render_person_card, retrieve_candidates, retrieve_candidates_with_hidden_rg,
};
use tempfile::TempDir;

const GEN_ID: &str = "2026-12";
const N_SHARDS: u32 = 4;
const DEPTH: u8 = 2;

const RG_MAIN: &str = "11111111-2222-3333-4444-555555555555";
const REL_MAIN: &str = "66666666-7777-8888-9999-aaaaaaaaaaaa";
const RG_OVERFLOW_SINGLE: &str = "22222222-2222-3333-4444-555555555555";
const RG_OVERFLOW_CHUNKED: &str = "33333333-2222-3333-4444-555555555555";
const RG_BONUS: &str = "44444444-2222-3333-4444-555555555555";
const RG_TRUNC: &str = "55555555-2222-3333-4444-555555555555";
const RG_SAT: &str = "66666666-2222-3333-4444-555555555555";
const RG_DRIFT: &str = "77777777-2222-3333-4444-555555555555";
const RG_EP: &str = "88888888-2222-3333-4444-555555555555";
const RG_EP_VERBATIM: &str = "99999999-2222-3333-4444-555555555555";
const RG_EP_STRIPPED: &str = "aaaaaaaa-2222-3333-4444-555555555555";
const RG_TITLE_TRUNC: &str = "bbbbbbbb-2222-3333-4444-555555555555";
const REC_MAIN_1: &str = "bbbbbbbb-cccc-dddd-eeee-ffffffffffff";
const ARTIST_MAIN: &str = "aaaaaaaa-1111-2222-3333-444444444444";

type OwnedRecord = (Vec<u8>, RecordKind, Vec<u8>);

struct MiniArchiveBuilder {
    dir: TempDir,
    ns_records: BTreeMap<NamespaceId, Vec<OwnedRecord>>,
    blobs: BTreeMap<String, BlobMeta>,
    dicts: BTreeMap<NamespaceId, (ZstdDict, DictMeta)>,
}

impl MiniArchiveBuilder {
    fn new() -> Self {
        Self {
            dir: TempDir::new().unwrap(),
            ns_records: BTreeMap::new(),
            blobs: BTreeMap::new(),
            dicts: BTreeMap::new(),
        }
    }

    fn write_blob(&self, wire: &[u8]) -> ([u8; 32], String) {
        let hash = *blake3::hash(wire).as_bytes();
        let hex_str = hex::encode(hash);
        let rel = blob_rel_path(&hex_str).unwrap();
        let full = self.dir.path().join(rel);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, wire).unwrap();
        (hash, hex_str)
    }

    fn add_vocab(&mut self, label: &str, raw_json: &[u8]) {
        let wire = compress_blob(raw_json, 3, ObjectClass::MetaBlob).unwrap();
        let (_, hex_str) = self.write_blob(&wire);
        self.blobs.insert(
            label.to_string(),
            BlobMeta {
                blake3: hex_str,
                wire_bytes: wire.len(),
                raw_bytes: raw_json.len(),
            },
        );
    }

    fn add_dict(&mut self, ns: NamespaceId, dict: ZstdDict) {
        let wire = compress_blob(dict.bytes(), 3, ObjectClass::Dict).unwrap();
        let (_, hex_str) = self.write_blob(&wire);
        let meta = DictMeta {
            blake3: hex_str,
            dict_id: dict.dict_id(),
            wire_bytes: wire.len(),
            raw_bytes: dict.bytes().len(),
        };
        self.dicts.insert(ns, (dict, meta));
    }

    fn add_inline(&mut self, ns: NamespaceId, key: Vec<u8>, body: Vec<u8>) {
        self.ns_records
            .entry(ns)
            .or_default()
            .push((key, RecordKind::Inline, body));
    }

    fn add_overflow_single(&mut self, ns: NamespaceId, key: Vec<u8>, raw_body: &[u8]) {
        let wire = compress_blob(raw_body, 3, ObjectClass::OverflowSingle).unwrap();
        let (hash, hex_str) = self.write_blob(&wire);
        let stub = OverflowStub::Single {
            blake3: hash,
            blake3_hex: hex_str,
            raw_bytes: raw_body.len(),
        };
        let stub_bytes = encode_overflow_stub(&stub).unwrap();
        self.ns_records
            .entry(ns)
            .or_default()
            .push((key, RecordKind::Overflow, stub_bytes));
    }

    fn add_overflow_chunked(&mut self, ns: NamespaceId, key: Vec<u8>, page1: &[u8], page2: &[u8]) {
        let w1 = compress_blob(page1, 3, ObjectClass::OverflowPage).unwrap();
        let w2 = compress_blob(page2, 3, ObjectClass::OverflowPage).unwrap();
        let (h1, hex1) = self.write_blob(&w1);
        let (h2, hex2) = self.write_blob(&w2);
        let stub = OverflowStub::Chunked {
            pages: vec![(h1, hex1), (h2, hex2)],
            raw_bytes: page1.len() + page2.len(),
        };
        let stub_bytes = encode_overflow_stub(&stub).unwrap();
        self.ns_records
            .entry(ns)
            .or_default()
            .push((key, RecordKind::Overflow, stub_bytes));
    }

    fn finish(self) -> TempDir {
        let mut manifest_ns = BTreeMap::new();

        for (ns, recs) in &self.ns_records {
            let mut buckets: Vec<Vec<OwnedRecord>> = vec![Vec::new(); N_SHARDS as usize];
            for r in recs {
                let sid = shard_id(&r.0, N_SHARDS).unwrap();
                buckets[sid as usize].push(r.clone());
            }

            let dict_entry = self.dicts.get(ns);
            let mut compressed_shards: Vec<(u8, u32, u32, Vec<u8>)> =
                Vec::with_capacity(N_SHARDS as usize);
            let mut leaves: Vec<[u8; 32]> = Vec::with_capacity(N_SHARDS as usize);

            for (sid, bucket) in buckets.iter_mut().enumerate() {
                bucket.sort_by(|a, b| a.0.cmp(&b.0));
                let raw = encode_sorted_records(
                    bucket.iter().map(|(k, kind, body)| ShardRecord {
                        key: k,
                        kind: *kind,
                        body,
                    }),
                    Some((sid as u32, N_SHARDS)),
                )
                .unwrap();

                let (flags, dict_id, payload) = match dict_entry {
                    Some((dict, _)) => (
                        FLAG_ZSTD | FLAG_DICT,
                        dict.dict_id(),
                        compress_shard(&raw, 3, Some(dict)).unwrap(),
                    ),
                    None => (FLAG_ZSTD, 0, compress_shard(&raw, 3, None).unwrap()),
                };
                let leaf = leaf_hash(
                    ns.as_u16(),
                    sid as u32,
                    flags,
                    dict_id,
                    raw.len() as u32,
                    &payload,
                );
                leaves.push(leaf);
                compressed_shards.push((flags, dict_id, raw.len() as u32, payload));
            }

            let tree = MerkleTree::build(&leaves).unwrap();
            let root = tree.root();
            for (sid, (flags, dict_id, ulen, payload)) in compressed_shards.into_iter().enumerate()
            {
                let proof = tree.proof(sid as u32).unwrap();
                let wire = encode_rma1_shard(flags, dict_id, ulen, &proof, &payload).unwrap();
                let rel = shard_rel_path(GEN_ID, *ns, sid as u32).unwrap();
                let full = self.dir.path().join(rel);
                fs::create_dir_all(full.parent().unwrap()).unwrap();
                fs::write(full, wire).unwrap();
            }

            manifest_ns.insert(
                ns.as_u16().to_string(),
                NamespaceMeta {
                    n_shards: N_SHARDS,
                    depth: DEPTH,
                    merkle_root: hex::encode(root),
                    dict: dict_entry.map(|(_, m)| m.clone()),
                    optional: ns.spec().optional_by_default,
                },
            );
        }

        let manifest = Manifest {
            schema_version: 1,
            generation_id: GEN_ID.into(),
            unicode_version: "16.0.0".into(),
            created_at_unix: 1_796_083_200,
            namespaces: manifest_ns,
            blobs: self.blobs,
            changed_in_gen: None,
        };
        let manifest_path = self.dir.path().join(format!("v1/{GEN_ID}/manifest.json"));
        fs::create_dir_all(manifest_path.parent().unwrap()).unwrap();
        fs::write(manifest_path, serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();
        self.dir
    }
}

fn build_fixture_archive() -> TempDir {
    let mut b = MiniArchiveBuilder::new();

    // Train a real zstd dictionary for `albums`
    let samples: Vec<Vec<u8>> = (0..64)
        .map(|i| {
            format!(r#"{{"k":"mb","t":"Sample {i:02}","y":2004,"pt":"Album","g":["Electronic"]}}"#)
                .into_bytes()
        })
        .collect();
    let album_dict = train_dict(&samples, 8192).unwrap();
    b.add_dict(NamespaceId::Albums, album_dict);

    // Vocabularies
    b.add_vocab("vocab_mb_attrs", br#"{"194":"synthesizer","200":"mixing"}"#);
    b.add_vocab(
        "vocab_mw_genres",
        br#"{"HFD0012":{"en":"Electronic","nl":"Elektronisch"}}"#,
    );

    // Inline album record with `mb_p`, `dc_p` (sharing cleaned name
    // "Morgan Vale" across MB UUID vs unlinked Discogs numeric ID for display_dedup),
    // and derived-link provenance `dl`.
    let mb_morgan_uuid = "cccccccc-1111-2222-3333-444444444444";
    let main_album = serde_json::json!({
        "k": "mb",
        "t": "Northern Lanterns",
        "y": 2004,
        "pt": "Album",
        "ac": [{"id": format!("a:{ARTIST_MAIN}"), "n": "Glass Harbor"}],
        "dc_m": 555,
        "mb_r": REL_MAIN,
        "qid": 99001,
        "tr": [
            {"d": 1, "p": 1, "t": "Fog Bell", "ds": 2400, "rec": REC_MAIN_1},
            {"d": 1, "p": 2, "t": "Low Tide", "ds": 1800},
            {"d": 1, "p": 3, "t": "Pier Lights", "ds": 3100},
            {"d": 1, "p": 4, "t": "Harbor Mist", "ds": 2950}
        ],
        "mb_p": {
            "R": ["instrument: synthesizer", "producer"],
            "a": [ARTIST_MAIN],
            "c": {"l": [[0, [0]]]},
            "cr": {"l": [[0]]},
            "format_version": 1,
            "l": [[["fog bell", 0], ["low tide", 1]]],
            "norm_version": 1,
            "p": [
                [ARTIST_MAIN, "Glass Harbor", []],
                [mb_morgan_uuid, "Morgan Vale", []]
            ],
            "r": [[0, {"p": [[1]]}]],
            "rr": [{"p": [[1]]}]
        },
        "dc_p": {
            "R": ["Mastered By", "Producer"],
            "a": [],
            "e": [[0, 0, 2]],
            "format_version": 1,
            "norm_version": 1,
            "p": [["4242", "Morgan Vale", []]],
            "s": [{"M": [[0, [0, 1]]], "p": [[0, null]]}],
            "sr": [{"M": [[0]], "p": [[1]]}],
            "t": [["fog bell", "low tide"]]
        },
        "dl": {"tier": "m1_exact_title_tracks", "dc_id": "dm:555"},
        "g": ["Electronic"],
        "s": ["Ambient"],
        "st_co": [{"k": "recorded_at", "n": "Pinecone Sound Studio", "dc_id": 7711}],
        "urls": [{"k": "wikidata", "u": "https://www.wikidata.org/wiki/Q99001"}]
    });
    b.add_inline(
        NamespaceId::Albums,
        format!("m:{RG_MAIN}").into_bytes(),
        serde_json::to_vec(&main_album).unwrap(),
    );

    // Bonus disc parent album (for Stage 1 mp > 1 & tag sanity tests)
    let bonus_album = serde_json::json!({
        "k": "mb",
        "t": "Completely Different Box Anthology",
        "y": 2005
    });
    b.add_inline(
        NamespaceId::Albums,
        format!("m:{RG_BONUS}").into_bytes(),
        serde_json::to_vec(&bonus_album).unwrap(),
    );

    // Single-blob overflow album (> 48 KB)
    let big_notes = "A".repeat(52_000);
    let single_ov =
        serde_json::json!({"k":"mb","t":"Single Overflow Album","y":2010,"s":[big_notes]});
    b.add_overflow_single(
        NamespaceId::Albums,
        format!("m:{RG_OVERFLOW_SINGLE}").into_bytes(),
        &serde_json::to_vec(&single_ov).unwrap(),
    );

    // Chunked 2-page overflow album
    let chunked_val = serde_json::json!({
        "k": "mb",
        "t": "Chunked Overflow Album",
        "y": 2011,
        "s": ["B".repeat(60_000)]
    });
    let chunked_json = serde_json::to_vec(&chunked_val).unwrap();
    let mid = chunked_json.len() / 2;
    b.add_overflow_chunked(
        NamespaceId::Albums,
        format!("m:{RG_OVERFLOW_CHUNKED}").into_bytes(),
        &chunked_json[..mid],
        &chunked_json[mid..],
    );

    // Person record with `<namevariations>` (`nv`) and role-class `dc` credit.
    let person = serde_json::json!({
        "n": "Glass Harbor",
        "sn": "Harbor, Glass",
        "ty": "Group",
        "ar": "CA",
        "nv": ["G. Harbor", "The Glass Harbor"],
        "ls": {"b": "2001", "ended": false},
        "qid": 99002,
        "p18": {"file": "Glass_Harbor_Live.jpg", "w": 800, "h": 600},
        "dg": [{"id": format!("m:{RG_MAIN}"), "t": "Northern Lanterns"}],
        "dc": [{"id": format!("m:{RG_MAIN}"), "t": "Northern Lanterns", "y": 2004, "r": "p"}],
        "urls": [{"k": "wikidata", "u": "https://www.wikidata.org/wiki/Q99002"}]
    });
    b.add_inline(
        NamespaceId::People,
        format!("a:{ARTIST_MAIN}").into_bytes(),
        serde_json::to_vec(&person).unwrap(),
    );

    // Stage 1: id/discid (normal mp=1 AND bonus-disc mp=2) + id/cdstubs
    let did_main = decode_discid("AAECAwQFBgcICQoLDA0ODxAREhM-").unwrap();
    b.add_inline(
        NamespaceId::IdDiscId,
        did_main.to_vec(),
        serde_json::to_vec(&serde_json::json!({
            "c": [{"rg": RG_MAIN, "r": REL_MAIN, "mp": 1, "tc": 4}]
        }))
        .unwrap(),
    );
    let did_bonus = [0x22u8; 20];
    b.add_inline(
        NamespaceId::IdDiscId,
        did_bonus.to_vec(),
        serde_json::to_vec(&serde_json::json!({
            "c": [{"rg": RG_BONUS, "r": REL_MAIN, "mp": 2, "tc": 4}]
        }))
        .unwrap(),
    );
    let did_bonus_trunc = [0x44u8; 20];
    b.add_inline(
        NamespaceId::IdDiscId,
        did_bonus_trunc.to_vec(),
        serde_json::to_vec(&serde_json::json!({
            "c": [{"rg": RG_TITLE_TRUNC, "r": REL_MAIN, "mp": 2, "tc": 4}]
        }))
        .unwrap(),
    );
    let did_stub = [0x33u8; 20];
    b.add_inline(
        NamespaceId::IdCdStubs,
        did_stub.to_vec(),
        serde_json::to_vec(&serde_json::json!({
            "a": "Glass Harbor",
            "t": "Northern Lanterns",
            "tc": 4
        }))
        .unwrap(),
    );
    // Stage 1 tie (two RGs sharing one DiscID) for tie-preservation tests.
    let did_tie = [0x55u8; 20];
    b.add_inline(
        NamespaceId::IdDiscId,
        did_tie.to_vec(),
        serde_json::to_vec(&serde_json::json!({
            "c": [
                {"rg": RG_MAIN, "r": REL_MAIN, "mp": 1, "tc": 4},
                {"rg": RG_BONUS, "r": REL_MAIN, "mp": 1, "tc": 4}
            ]
        }))
        .unwrap(),
    );

    // Stage 2: id/barcode
    let bc_norm = normalize_barcode("0-012345-678905").unwrap();
    let th_main = barcode_title_hash("Northern Lanterns").unwrap();
    b.add_inline(
        NamespaceId::IdBarcode,
        bc_norm.into_bytes(),
        serde_json::to_vec(&serde_json::json!({
            "c": [
                {"id": format!("m:{RG_MAIN}"), "tc": [4], "th": th_main},
                {"id": format!("m:{RG_BONUS}"), "tc": [4], "th": "00000000"}
            ]
        }))
        .unwrap(),
    );

    // Stage 3 / 3b: id/dur_ds (normal, truncated, saturated, drift target)
    let normal_durs = vec![2400u16, 1800, 3100, 2950];
    let normal_key = DurCellKey::from_durs_ds(&normal_durs).unwrap();
    let (normal_body, _) = encode_dur_cell(
        4,
        vec![DurEntry {
            rg_uuid: parse_uuid_bytes(RG_MAIN).unwrap(),
            rel_uuid: parse_uuid_bytes(REL_MAIN).unwrap(),
            medium_pos: 1,
            durs_ds: normal_durs,
        }],
    )
    .unwrap();
    b.add_inline(
        NamespaceId::IdDurDs,
        normal_key.to_bytes().to_vec(),
        normal_body,
    );

    let trunc_durs = vec![1000u16, 1100, 1200, 1300];
    let trunc_key = DurCellKey::from_durs_ds(&trunc_durs).unwrap();
    let (mut trunc_body, _) = encode_dur_cell(
        4,
        vec![DurEntry {
            rg_uuid: parse_uuid_bytes(RG_TRUNC).unwrap(),
            rel_uuid: parse_uuid_bytes(REL_MAIN).unwrap(),
            medium_pos: 1,
            durs_ds: trunc_durs,
        }],
    )
    .unwrap();
    trunc_body[2] |= DUR_FLAG_TRUNCATED;
    b.add_inline(
        NamespaceId::IdDurDs,
        trunc_key.to_bytes().to_vec(),
        trunc_body,
    );

    let sat_durs = vec![DUR_SATURATED_DS; 4];
    let sat_key = DurCellKey::from_durs_ds(&sat_durs).unwrap();
    let (sat_body, _) = encode_dur_cell(
        4,
        vec![DurEntry {
            rg_uuid: parse_uuid_bytes(RG_SAT).unwrap(),
            rel_uuid: parse_uuid_bytes(REL_MAIN).unwrap(),
            medium_pos: 1,
            durs_ds: sat_durs,
        }],
    )
    .unwrap();
    b.add_inline(NamespaceId::IdDurDs, sat_key.to_bytes().to_vec(), sat_body);

    let drift_durs = vec![4200u16, 3600, 5100, 4800];
    let drift_key = DurCellKey::from_durs_ds(&drift_durs).unwrap();
    let (drift_body, _) = encode_dur_cell(
        4,
        vec![DurEntry {
            rg_uuid: parse_uuid_bytes(RG_DRIFT).unwrap(),
            rel_uuid: parse_uuid_bytes(REL_MAIN).unwrap(),
            medium_pos: 1,
            durs_ds: drift_durs,
        }],
    )
    .unwrap();
    b.add_inline(
        NamespaceId::IdDurDs,
        drift_key.to_bytes().to_vec(),
        drift_body,
    );

    // 3-track (tc == 3) candidate-only duration cell for `RG_EP`.
    let tc3_durs = vec![1900u16, 2300, 2750];
    let tc3_key = DurCellKey::from_durs_ds(&tc3_durs).unwrap();
    let (tc3_body, _) = encode_dur_cell(
        3,
        vec![DurEntry {
            rg_uuid: parse_uuid_bytes(RG_EP).unwrap(),
            rel_uuid: parse_uuid_bytes(REL_MAIN).unwrap(),
            medium_pos: 1,
            durs_ds: tc3_durs,
        }],
    )
    .unwrap();
    b.add_inline(NamespaceId::IdDurDs, tc3_key.to_bytes().to_vec(), tc3_body);

    // Stage 4: id/title (mixed m: + dm: priority, plus EP fallback target)
    for k in title_index_keys("Glass Harbor", "Northern Lanterns") {
        b.add_inline(
            NamespaceId::IdTitle,
            k,
            serde_json::to_vec(&serde_json::json!({
                "c": [
                    {"id": format!("m:{RG_MAIN}"), "y": 2004, "tc": [4]},
                    {"id": "dm:999999", "y": 2004, "tc": [4]}
                ],
                "truncated": false
            }))
            .unwrap(),
        );
    }
    for k in title_index_keys("Glass Harbor", "Harbor Echoes") {
        b.add_inline(
            NamespaceId::IdTitle,
            k,
            serde_json::to_vec(&serde_json::json!({
                "c": [{"id": format!("m:{RG_EP}"), "y": 2006, "tc": [3]}],
                "truncated": false
            }))
            .unwrap(),
        );
    }
    // verbatim EP hit vs stripped base title (suffix fallback must not merge on verbatim hit)
    for k in title_index_keys("Glass Harbor", "Midnight Waves EP") {
        b.add_inline(
            NamespaceId::IdTitle,
            k,
            serde_json::to_vec(&serde_json::json!({
                "c": [{"id": format!("m:{RG_EP_VERBATIM}"), "y": 2008, "tc": [4]}],
                "truncated": false
            }))
            .unwrap(),
        );
    }
    for k in title_index_keys("Glass Harbor", "Midnight Waves") {
        b.add_inline(
            NamespaceId::IdTitle,
            k,
            serde_json::to_vec(&serde_json::json!({
                "c": [{"id": format!("m:{RG_EP_STRIPPED}"), "y": 2007, "tc": [4]}],
                "truncated": false
            }))
            .unwrap(),
        );
    }
    // truncated Stage 4 TitleRecord with 1 candidate must NOT auto-attach
    for k in title_index_keys("Glass Harbor", "Truncated Anthology") {
        b.add_inline(
            NamespaceId::IdTitle,
            k,
            serde_json::to_vec(&serde_json::json!({
                "c": [{"id": format!("m:{RG_TITLE_TRUNC}"), "y": 2009, "tc": [4]}],
                "truncated": true
            }))
            .unwrap(),
        );
    }

    // Stage 4: ambiguous 3-track title (`Twin Three Track`) for tc == 3 tie-break test.
    for k in title_index_keys("Glass Harbor", "Twin Three Track") {
        b.add_inline(
            NamespaceId::IdTitle,
            k,
            serde_json::to_vec(&serde_json::json!({
                "c": [
                    {"id": format!("m:{RG_EP}"), "y": 2006, "tc": [3]},
                    {"id": format!("m:{RG_BONUS}"), "y": 2005, "tc": [3]}
                ],
                "truncated": false
            }))
            .unwrap(),
        );
    }

    // Redirects (explicit `dm:`, derived `dr:` chained through GID redirect, and cycle)
    let rg_old_alias = "dddddddd-2222-3333-4444-555555555555";
    b.add_inline(
        NamespaceId::Redirects,
        b"dm:555".to_vec(),
        serde_json::to_vec(&serde_json::json!({"to": format!("m:{RG_MAIN}")})).unwrap(),
    );
    b.add_inline(
        NamespaceId::Redirects,
        b"dr:456".to_vec(),
        serde_json::to_vec(&serde_json::json!({"to": format!("m:{rg_old_alias}")})).unwrap(),
    );
    b.add_inline(
        NamespaceId::GidRedirects,
        format!("g:{rg_old_alias}").into_bytes(),
        serde_json::to_vec(&serde_json::json!({"to": RG_MAIN})).unwrap(),
    );
    b.add_inline(
        NamespaceId::Redirects,
        b"dm:9001".to_vec(),
        serde_json::to_vec(&serde_json::json!({"to": "dm:9002"})).unwrap(),
    );
    b.add_inline(
        NamespaceId::Redirects,
        b"dm:9002".to_vec(),
        serde_json::to_vec(&serde_json::json!({"to": "dm:9001"})).unwrap(),
    );

    // DiscID that exists in BOTH `id/discid` (sole RG_MAIN) and `id/cdstubs`
    // to verify absent-mode `hidden_rg` falls back cleanly to `id/cdstubs`.
    let did_both = [0x66u8; 20];
    b.add_inline(
        NamespaceId::IdDiscId,
        did_both.to_vec(),
        serde_json::to_vec(&serde_json::json!({
            "c": [{"rg": RG_MAIN, "r": REL_MAIN, "mp": 1, "tc": 4}]
        }))
        .unwrap(),
    );
    b.add_inline(
        NamespaceId::IdCdStubs,
        did_both.to_vec(),
        serde_json::to_vec(&serde_json::json!({
            "a": "Glass Harbor",
            "t": "Harbor Echoes",
            "tc": 3
        }))
        .unwrap(),
    );

    // Layer 2: Muziekweb + AcousticBrainz
    b.add_inline(
        NamespaceId::Layer2Muziekweb,
        format!("m:{RG_MAIN}").into_bytes(),
        serde_json::to_vec(&serde_json::json!({
            "mw_id": "JK123456",
            "mw_url": "https://www.muziekweb.nl/Link/JK123456/",
            "genres": ["HFD0012"],
            "performers": [{"mw_id": "M00000123456", "n": "Glass Harbor"}]
        }))
        .unwrap(),
    );
    b.add_inline(
        NamespaceId::Layer2AcousticBrainz,
        format!("rec:{REC_MAIN_1}").into_bytes(),
        serde_json::to_vec(&serde_json::json!({
            "bpm": 118.5, "key": "D", "scale": "minor", "loudness": -9.4, "n_sub": 4
        }))
        .unwrap(),
    );

    // Layer 3: Wiki (album + artist)
    b.add_inline(
        NamespaceId::Layer3Wiki,
        b"q:99001".to_vec(),
        serde_json::to_vec(&serde_json::json!({
            "tasl": {
                "title": "Northern Lanterns",
                "url": "https://en.wikipedia.org/wiki/Northern_Lanterns",
                "rev_id": 1234567,
                "date_modified": "2026-12-01T00:00:00Z",
                "license_id": "CC-BY-SA-4.0"
            },
            "abstract": "Northern Lanterns is a studio album by Glass Harbor."
        }))
        .unwrap(),
    );
    b.add_inline(
        NamespaceId::Layer3Wiki,
        b"q:99002".to_vec(),
        serde_json::to_vec(&serde_json::json!({
            "tasl": {
                "title": "Glass Harbor",
                "url": "https://en.wikipedia.org/wiki/Glass_Harbor",
                "rev_id": 7654321,
                "date_modified": "2026-12-01T00:00:00Z",
                "license_id": "CC-BY-SA-4.0"
            },
            "abstract": "Glass Harbor is an electronic ensemble.",
            "inf_in": [101],
            "inf_out": [202]
        }))
        .unwrap(),
    );

    b.finish()
}

#[test]
fn end_to_end_archive_roundtrip_overflow_and_render() {
    let dir = build_fixture_archive();
    let uri = format!("file://{}", dir.path().display());
    let archive = OfflineArchive::open(&uri, None, None).unwrap();
    assert_eq!(archive.generation_id(), GEN_ID);

    let (dicts, blobs) = archive.verify_manifest_blobs().unwrap();
    assert_eq!(dicts, 1);
    assert_eq!(blobs, 2);

    for (ns, meta) in archive.manifest().known_namespaces() {
        for sid in 0..meta.n_shards {
            archive.verify_shard(ns, sid).unwrap();
        }
    }

    // Verified miss returns Ok(None)
    assert!(
        archive
            .get_raw(
                NamespaceId::Albums,
                b"m:00000000-0000-0000-0000-000000000000"
            )
            .unwrap()
            .is_none()
    );

    // Single & chunked overflow records reassemble cleanly
    let single: serde_json::Value = archive
        .get_json(
            NamespaceId::Albums,
            format!("m:{RG_OVERFLOW_SINGLE}").as_bytes(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(single["t"], "Single Overflow Album");
    assert_eq!(single["s"][0].as_str().unwrap().len(), 52_000);

    let chunked: serde_json::Value = archive
        .get_json(
            NamespaceId::Albums,
            format!("m:{RG_OVERFLOW_CHUNKED}").as_bytes(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(chunked["t"], "Chunked Overflow Album");
    assert_eq!(chunked["s"][0].as_str().unwrap().len(), 60_000);

    // Album & person plain-text cards include credits, display_dedup,
    // derived-link provenance, `<namevariations>`, overlays & attributions.
    let album_card = render_album_card(&archive, &format!("m:{RG_MAIN}")).unwrap();
    assert!(album_card.contains("Northern Lanterns"));
    assert!(album_card.contains("Derived link: dm:555 (m1_exact_title_tracks)"));
    assert!(album_card.contains("Pinecone Sound Studio"));
    assert!(album_card.contains("instrument: synthesizer"));
    // Morgan Vale appears in both `mb_p` (MB UUID) and `dc_p` (unlinked "4242") as Producer,
    // so display_dedup merges them into `[MB+DC]`.
    assert!(album_card.contains("Morgan Vale"));
    assert!(album_card.contains("[MB+DC]"));
    assert!(album_card.contains("Mastered By"));
    assert!(album_card.contains("ODC-By 1.0"));
    assert!(album_card.contains("Electronic (HFD0012)"));
    assert!(album_card.contains("AcousticBrainz CC0"));
    assert!(album_card.contains("CC-BY-SA-4.0"));

    // Both `a:<uuid>` and `ma:<uuid>` aliases work for person cards
    let person_card = render_person_card(&archive, &format!("ma:{ARTIST_MAIN}")).unwrap();
    assert!(person_card.contains("Glass Harbor"));
    assert!(person_card.contains("Name variations: G. Harbor, The Glass Harbor"));
    assert!(person_card.contains("Producer: Northern Lanterns (2004)"));
    assert!(person_card.contains("Glass_Harbor_Live.jpg"));
    assert!(person_card.contains("Influenced by: Q101"));
    assert!(person_card.contains("CC-BY-SA-4.0"));
}

/// A person's record says that something was cut, but not which list. The card names those
/// that can be it.
#[test]
fn a_person_card_says_that_a_list_was_cut() {
    let listed = |n: usize| -> Vec<serde_json::Value> {
        (0..n)
            .map(|i| serde_json::json!({"id": format!("dm:{}", i + 1), "t": "Tide", "r": "w"}))
            .collect()
    };
    let mut b = MiniArchiveBuilder::new();
    for (key, dc, truncated) in [
        ("da:1", MAX_CREDITS_EMIT, true),
        ("da:2", MAX_CREDITS_EMIT, false),
        ("da:3", 1, true),
    ] {
        let mut person = serde_json::json!({"n": "Mole Player", "dc": listed(dc)});
        if truncated {
            person["truncated"] = true.into();
        }
        b.add_overflow_single(
            NamespaceId::People,
            key.into(),
            &serde_json::to_vec(&person).unwrap(),
        );
    }
    let dir = b.finish();
    let archive = OfflineArchive::open(&dir.path().display().to_string(), None, None).unwrap();
    let truncated = |key: &str| {
        let card = render_person_card(&archive, key).unwrap();
        card.lines()
            .find(|line| line.starts_with("Truncated"))
            .map(str::to_owned)
    };
    assert_eq!(
        truncated("da:1").as_deref(),
        Some("Truncated: something was cut. At their cap: DC credits (16384)")
    );
    assert_eq!(truncated("da:2"), None, "a full list that was not cut");
    assert_eq!(
        truncated("da:3").as_deref(),
        Some("Truncated: something was cut")
    );
}

#[cfg(feature = "cli")]
#[test]
fn two_builds_are_compared_and_the_links_of_one_listed() {
    use atlas_reader::{compare_archives, list_links};

    let build = |changed: bool| {
        let mut b = MiniArchiveBuilder::new();
        let mut album = |key: &str, body: serde_json::Value| {
            let body = serde_json::to_vec(&body).unwrap();
            b.add_inline(NamespaceId::Albums, key.into(), body);
        };
        let title = if changed { "Ebb" } else { "Tide" };
        album(
            &format!("m:{RG_MAIN}"),
            serde_json::json!({"k": "mb", "t": title, "dc_m": 7}),
        );
        let derived = serde_json::json!({"tier": "link_step_a", "dc_id": "dr:9"});
        album(
            &format!("m:{RG_EP}"),
            serde_json::json!({"k": "mb", "t": "Mole", "dl": derived}),
        );
        let only_one_has = if changed { "dm:2" } else { "dm:1" };
        album(only_one_has, serde_json::json!({"k": "dm", "t": "Pier"}));
        for (entry, to) in [("dm:7", RG_MAIN), ("dr:9", RG_EP)] {
            let body = serde_json::json!({"to": format!("m:{to}")});
            let body = serde_json::to_vec(&body).unwrap();
            b.add_inline(NamespaceId::Redirects, entry.into(), body);
        }
        if changed {
            let body = br#"{"n":"Mole Player"}"#.to_vec();
            b.add_inline(NamespaceId::People, b"da:5".to_vec(), body);
        }
        b.finish()
    };
    let (old, new) = (build(false), build(true));
    let open = |dir: &TempDir| {
        OfflineArchive::open(&dir.path().display().to_string(), None, None).unwrap()
    };
    let (old, new) = (open(&old), open(&new));

    let mut diffs = Vec::new();
    let totals = compare_archives(&old, &new, &mut diffs).unwrap();
    let mut lines: Vec<_> = std::str::from_utf8(&diffs)
        .unwrap()
        .lines()
        .skip(1)
        .collect();
    lines.sort_unstable();
    let changed = format!("albums\tm:{RG_MAIN}\tchanged\tt");
    assert_eq!(
        lines,
        [
            "albums\tdm:1\tremoved\t",
            "albums\tdm:2\tadded\t",
            &changed,
            "people\tda:5\tadded\t",
        ]
    );
    let of = |ns| totals.iter().find(|(n, _)| *n == ns).unwrap().1;
    let albums = of(NamespaceId::Albums);
    assert_eq!((albums.old_records, albums.new_records), (3, 3));
    assert_eq!((albums.changed, albums.added, albums.removed), (1, 1, 1));
    let same = of(NamespaceId::Redirects).same_shards;
    assert_eq!(same, u64::from(N_SHARDS));
    // Only the new build has people, and neither order of the two hides it.
    let people = of(NamespaceId::People);
    assert_eq!((people.old_records, people.added), (0, 1));
    let back = compare_archives(&new, &old, &mut Vec::new()).unwrap();
    assert!(
        back.iter()
            .any(|(ns, d)| *ns == NamespaceId::People && d.removed == 1)
    );

    let (mut albums, mut redirects) = (Vec::new(), Vec::new());
    list_links(&new, &mut albums, &mut redirects).unwrap();
    let sorted = |bytes: Vec<u8>| {
        let text = String::from_utf8(bytes).unwrap();
        let mut lines: Vec<_> = text.lines().skip(1).map(str::to_owned).collect();
        lines.sort_unstable();
        lines
    };
    assert_eq!(
        sorted(albums),
        [format!("m:{RG_MAIN}\t7\t"), format!("m:{RG_EP}\t\tdr:9")]
    );
    assert_eq!(
        sorted(redirects),
        [format!("dm:7\tm:{RG_MAIN}"), format!("dr:9\tm:{RG_EP}")]
    );
}

#[test]
fn identification_waterfall_stages_and_guardrails() {
    let dir = build_fixture_archive();
    let archive = OfflineArchive::open(&dir.path().display().to_string(), None, None).unwrap();
    let opts = IdentifyOptions {
        compute_exhaustive: true,
        ..IdentifyOptions::default()
    };

    // Stage 1: unique DiscID auto-attaches
    let q_s1 = FolderQuery {
        n_tracks: 4,
        album: "Northern Lanterns".into(),
        disc_ids: vec![DiscIdInput {
            disc_id: "AAECAwQFBgcICQoLDA0ODxAREhM-".into(),
            audio_exact: true,
            provisional: false,
        }],
        ..FolderQuery::default()
    };
    let out_s1 = identify_folder(&archive, &q_s1, opts).unwrap();
    assert_eq!(out_s1.chosen_rg.as_deref(), Some(RG_MAIN));
    assert!(out_s1.auto_attach);
    assert_eq!(out_s1.stage, IdentifyStage::Stage1DiscIdUnique);

    // Stage 1 bonus-disc guardrail (mp > 1) blocks auto-attach without title confirmation
    let q_bonus = FolderQuery {
        n_tracks: 4,
        artist: "Glass Harbor".into(),
        album: "Standalone EP".into(),
        disc_ids: vec![DiscIdInput {
            disc_id: encode_discid(&[0x22u8; 20]),
            audio_exact: true,
            provisional: false,
        }],
        ..FolderQuery::default()
    };
    let out_bonus = identify_folder(&archive, &q_bonus, opts).unwrap();
    assert!(!out_bonus.auto_attach);
    assert_eq!(out_bonus.chosen_rg.as_deref(), Some(RG_BONUS));
    assert!(
        out_bonus
            .reachable_candidates
            .contains(&format!("m:{RG_BONUS}"))
    );

    // Stage 3 duration-only tag sanity check blocks auto-attach when album tag strongly disagrees
    let q_disagree = FolderQuery {
        n_tracks: 4,
        artist: "Other Band".into(),
        album: "Unrelated Symphonies".into(),
        durations_ms: vec![240_100, 179_800, 310_200, 294_900],
        ..FolderQuery::default()
    };
    let out_disagree = identify_folder(&archive, &q_disagree, opts).unwrap();
    assert!(!out_disagree.auto_attach);
    assert!(out_disagree.blocked_by_tag_sanity);

    // Stage 1 CDStub hint feeds blank folder tags into Stage 4
    let q_stub = FolderQuery {
        n_tracks: 4,
        disc_ids: vec![DiscIdInput {
            disc_id: encode_discid(&[0x33u8; 20]),
            audio_exact: true,
            provisional: false,
        }],
        ..FolderQuery::default()
    };
    let out_stub = identify_folder(&archive, &q_stub, opts).unwrap();
    assert!(out_stub.cdstub_hint.is_some());
    assert_eq!(out_stub.chosen_rg.as_deref(), Some(RG_MAIN));
    assert!(out_stub.auto_attach);

    // Stage 2: barcode with title hash tie-break
    let q_s2 = FolderQuery {
        n_tracks: 4,
        album: "Northern Lanterns (Remastered)".into(),
        barcodes: vec!["0012345678905".into()],
        ..FolderQuery::default()
    };
    let out_s2 = identify_folder(&archive, &q_s2, opts).unwrap();
    assert_eq!(out_s2.chosen_rg.as_deref(), Some(RG_MAIN));
    assert!(out_s2.auto_attach);
    assert_eq!(out_s2.stage, IdentifyStage::Stage2BarcodeUnique);

    // Stage 3: normal duration match auto-attaches
    let q_s3 = FolderQuery {
        n_tracks: 4,
        durations_ms: vec![240_100, 179_800, 310_200, 294_900],
        ..FolderQuery::default()
    };
    let out_s3 = identify_folder(&archive, &q_s3, opts).unwrap();
    assert_eq!(out_s3.chosen_rg.as_deref(), Some(RG_MAIN));
    assert!(out_s3.auto_attach);
    assert_eq!(out_s3.stage, IdentifyStage::Stage3DurUnique);

    // Stage 3: truncated cell (cell_flags & 0x01) NEVER auto-attaches
    let q_trunc = FolderQuery {
        n_tracks: 4,
        durations_ms: vec![100_000, 110_000, 120_000, 130_000],
        ..FolderQuery::default()
    };
    let out_trunc = identify_folder(&archive, &q_trunc, opts).unwrap();
    assert!(!out_trunc.auto_attach);
    assert!(out_trunc.blocked_by_truncation);

    // Stage 3: saturated 65535 tracks NEVER auto-attach without Stage 4 title confirmation
    let q_sat = FolderQuery {
        n_tracks: 4,
        durations_ms: vec![7_000_000, 7_000_000, 7_000_000, 7_000_000],
        ..FolderQuery::default()
    };
    let out_sat = identify_folder(&archive, &q_sat, opts).unwrap();
    assert!(!out_sat.auto_attach);
    assert!(out_sat.blocked_by_saturation);

    // Stage 4: client-side trailing `EP` fallback & strict `m:` preference over `dm:`
    let q_ep = FolderQuery {
        n_tracks: 3,
        artist: "Glass Harbor".into(),
        album: "Harbor Echoes EP (Deluxe Edition)".into(),
        ..FolderQuery::default()
    };
    let out_ep = identify_folder(&archive, &q_ep, opts).unwrap();
    assert_eq!(out_ep.chosen_rg.as_deref(), Some(RG_EP));
    assert!(out_ep.auto_attach);
    assert_eq!(out_ep.stage, IdentifyStage::Stage4TitleTcUnique);

    let q_pref = FolderQuery {
        n_tracks: 4,
        artist: "Glass Harbor".into(),
        album: "Northern Lanterns: Bonus Edition".into(),
        ..FolderQuery::default()
    };
    let out_pref = identify_folder(&archive, &q_pref, opts).unwrap();
    assert_eq!(out_pref.chosen_rg.as_deref(), Some(RG_MAIN));
    assert!(out_pref.auto_attach);

    // Stage 4: suffix fallback is NOT merged when verbatim hits
    let q_verbatim_ep = FolderQuery {
        n_tracks: 4,
        artist: "Glass Harbor".into(),
        album: "Midnight Waves EP".into(),
        ..FolderQuery::default()
    };
    let out_verbatim_ep = identify_folder(&archive, &q_verbatim_ep, opts).unwrap();
    assert_eq!(out_verbatim_ep.chosen_rg.as_deref(), Some(RG_EP_VERBATIM));
    assert!(out_verbatim_ep.auto_attach);
    assert!(
        !out_verbatim_ep
            .reachable_candidates
            .contains(&format!("m:{RG_EP_STRIPPED}"))
    );

    // Stage 4: truncated TitleRecord blocks auto-attach even with 1 candidate
    let q_title_trunc = FolderQuery {
        n_tracks: 4,
        artist: "Glass Harbor".into(),
        album: "Truncated Anthology".into(),
        ..FolderQuery::default()
    };
    let out_title_trunc = identify_folder(&archive, &q_title_trunc, opts).unwrap();
    assert_eq!(out_title_trunc.chosen_rg.as_deref(), Some(RG_TITLE_TRUNC));
    assert!(!out_title_trunc.auto_attach);
    assert!(out_title_trunc.blocked_by_truncation);

    // Stage 1 mp > 1: truncated Stage 4 TitleRecord MUST NOT confirm bonus-disc auto-attach
    let q_bonus_trunc = FolderQuery {
        n_tracks: 4,
        artist: "Glass Harbor".into(),
        album: "Truncated Anthology".into(),
        disc_ids: vec![DiscIdInput {
            disc_id: encode_discid(&[0x44u8; 20]),
            audio_exact: true,
            provisional: false,
        }],
        ..FolderQuery::default()
    };
    let out_bonus_trunc = identify_folder(&archive, &q_bonus_trunc, opts).unwrap();
    assert_eq!(out_bonus_trunc.chosen_rg.as_deref(), Some(RG_TITLE_TRUNC));
    assert!(!out_bonus_trunc.auto_attach);
    assert!(out_bonus_trunc.blocked_by_truncation);

    // Stage 3b: pitch-normalized fallback recovers +1.8% drifted folder
    let drifted_ms: Vec<u64> = [420_000u64, 360_000, 510_000, 480_000]
        .iter()
        .map(|&ms| ((ms as f64) / 1.018).round() as u64)
        .collect();
    let q_3b = FolderQuery {
        n_tracks: 4,
        durations_ms: drifted_ms,
        ..FolderQuery::default()
    };
    let out_3b = identify_folder(&archive, &q_3b, opts).unwrap();
    assert_eq!(out_3b.chosen_rg.as_deref(), Some(RG_DRIFT));
    assert!(out_3b.auto_attach);
    assert_eq!(out_3b.stage, IdentifyStage::Stage3bPitchDurUnique);
}

#[test]
fn offline_archive_refuses_unsafe_uris_traversal_tamper_symlinks_and_fifos() {
    // Reject network URLs, remote file:// authorities, and UNC paths
    assert!(matches!(
        parse_local_archive_uri("https://example.invalid/v1"),
        Err(ReaderError::UnsafePath(_))
    ));
    assert!(matches!(
        parse_local_archive_uri("http://127.0.0.1/v1"),
        Err(ReaderError::UnsafePath(_))
    ));
    assert!(matches!(
        parse_local_archive_uri("file://remotehost/share/atlas"),
        Err(ReaderError::UnsafePath(_))
    ));
    assert!(matches!(
        parse_local_archive_uri(r"\\server\share\atlas"),
        Err(ReaderError::UnsafePath(_))
    ));
    assert!(matches!(
        parse_local_archive_uri("file:////server/share"),
        Err(ReaderError::UnsafePath(_))
    ));
    assert!(matches!(
        parse_local_archive_uri(r"file:///\\server\share"),
        Err(ReaderError::UnsafePath(_))
    ));
    assert!(matches!(
        parse_local_archive_uri("file:///%5C%5Cserver%5Cshare"),
        Err(ReaderError::UnsafePath(_))
    ));
    assert!(matches!(
        parse_local_archive_uri("file:///%2Fserver/share"),
        Err(ReaderError::UnsafePath(_))
    ));
    assert!(matches!(
        validate_rel_segments("../etc/passwd"),
        Err(ReaderError::UnsafePath(_))
    ));
    assert!(matches!(
        validate_rel_segments("v1\\2026-12\\manifest.json"),
        Err(ReaderError::UnsafePath(_))
    ));

    // Tampered shard fails Merkle verification on read
    let dir = build_fixture_archive();
    let shard_path = dir
        .path()
        .join(shard_rel_path(GEN_ID, NamespaceId::People, 0).unwrap());
    let mut raw = fs::read(&shard_path).unwrap();
    let last = raw.len() - 1;
    raw[last] ^= 0x01;
    fs::write(&shard_path, raw).unwrap();
    let archive = OfflineArchive::open(&dir.path().display().to_string(), None, None).unwrap();
    assert!(matches!(
        archive.verify_shard(NamespaceId::People, 0),
        Err(ReaderError::Format(AtlasFormatError::MerkleMismatch))
    ));

    // Unix-specific symlink and nonblocking FIFO refusal tests
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        use std::process::Command;

        // 1) Symlinked shard file refused
        let dir2 = build_fixture_archive();
        let real_shard = dir2
            .path()
            .join(shard_rel_path(GEN_ID, NamespaceId::People, 0).unwrap());
        let backup = dir2.path().join("outside.bin");
        fs::rename(&real_shard, &backup).unwrap();
        symlink(&backup, &real_shard).unwrap();
        let archive2 =
            OfflineArchive::open(&dir2.path().display().to_string(), None, None).unwrap();
        assert!(matches!(
            archive2.verify_shard(NamespaceId::People, 0),
            Err(ReaderError::UnsafeFileType(_))
        ));

        // 2) Named FIFO in shard slot returns UnsafeFileType immediately without blocking
        let dir3 = build_fixture_archive();
        let fifo_shard = dir3
            .path()
            .join(shard_rel_path(GEN_ID, NamespaceId::People, 0).unwrap());
        fs::remove_file(&fifo_shard).unwrap();
        let mkfifo_status = Command::new("mkfifo").arg(&fifo_shard).status().unwrap();
        assert!(mkfifo_status.success());
        let archive3 =
            OfflineArchive::open(&dir3.path().display().to_string(), None, None).unwrap();
        assert!(matches!(
            archive3.verify_shard(NamespaceId::People, 0),
            Err(ReaderError::UnsafeFileType(_))
        ));

        // 3) Swapping an intermediate directory inside an already-opened archive with a
        //    symlink fails closed on subsequent reads via chained openat(O_NOFOLLOW).
        let dir4 = build_fixture_archive();
        let archive4 =
            OfflineArchive::open(&dir4.path().display().to_string(), None, None).unwrap();
        let people_dir = dir4.path().join(format!("v1/{GEN_ID}/people"));
        let moved_people = dir4.path().join("moved_people");
        fs::rename(&people_dir, &moved_people).unwrap();
        symlink(&moved_people, &people_dir).unwrap();
        assert!(matches!(
            archive4.verify_shard(NamespaceId::People, 0),
            Err(ReaderError::UnsafeFileType(_))
        ));

        // 4) Symlinked archive root (even with trailing slash) is rejected on open.
        let root_parent = TempDir::new().unwrap();
        let root_link = root_parent.path().join("archive_link");
        symlink(dir4.path(), &root_link).unwrap();
        let link_with_slash = format!("{}/", root_link.display());
        assert!(matches!(
            OfflineArchive::open(&link_with_slash, None, None),
            Err(ReaderError::UnsafeFileType(_))
        ));
    }
}

#[test]
fn reader_and_verify_shard_reject_recursive_stubs_tampered_overflow_and_bad_dur_cells() {
    // 1) Recursive overflow stub inside an overflow blob rejected by both get_json & verify_shard
    let mut b_rec = MiniArchiveBuilder::new();
    let h = "b".repeat(64);
    let recursive_payload = format!(r#"{{"b":"{h}","n":100}}"#);
    let rec_key = format!("m:{RG_MAIN}").into_bytes();
    b_rec.add_overflow_single(
        NamespaceId::Albums,
        rec_key.clone(),
        recursive_payload.as_bytes(),
    );
    let dir_rec = b_rec.finish();
    let archive_rec =
        OfflineArchive::open(&dir_rec.path().display().to_string(), None, None).unwrap();
    assert!(matches!(
        archive_rec.get_json::<serde_json::Value>(NamespaceId::Albums, &rec_key),
        Err(ReaderError::Format(AtlasFormatError::InvalidOverflowStub(
            _
        )))
    ));
    let sid_rec = shard_id(&rec_key, N_SHARDS).unwrap();
    assert!(matches!(
        archive_rec.verify_shard(NamespaceId::Albums, sid_rec),
        Err(ReaderError::Format(AtlasFormatError::InvalidOverflowStub(
            _
        )))
    ));

    // 2) Disallowed outbound URL on inline album rejected by both get_json & verify_shard
    let mut b_url = MiniArchiveBuilder::new();
    let bad_url_album = serde_json::to_vec(&serde_json::json!({
        "k": "mb",
        "t": "Bad Link Album",
        "urls": [{"k": "bandcamp", "u": "http://evil.example/x"}]
    }))
    .unwrap();
    b_url.add_inline(NamespaceId::Albums, rec_key.clone(), bad_url_album);
    let dir_url = b_url.finish();
    let archive_url =
        OfflineArchive::open(&dir_url.path().display().to_string(), None, None).unwrap();
    assert!(matches!(
        archive_url.get_json::<serde_json::Value>(NamespaceId::Albums, &rec_key),
        Err(ReaderError::Format(AtlasFormatError::InvalidJson(_)))
    ));
    assert!(matches!(
        archive_url.verify_shard(NamespaceId::Albums, sid_rec),
        Err(ReaderError::Format(AtlasFormatError::InvalidJson(_)))
    ));

    // 3) verify_shard follows overflow blobs on disk and catches tampered blob bytes
    let mut b_tamper = MiniArchiveBuilder::new();
    let valid_ov = serde_json::to_vec(&serde_json::json!({
        "k": "mb",
        "t": "Tampered Overflow Target",
        "s": ["Z".repeat(50_000)]
    }))
    .unwrap();
    b_tamper.add_overflow_single(NamespaceId::Albums, rec_key.clone(), &valid_ov);
    let dir_tamper = b_tamper.finish();
    let blobs_dir = dir_tamper.path().join("v1/blobs");
    let mut tampered_any = false;
    for entry in fs::read_dir(&blobs_dir).unwrap() {
        let p = entry.unwrap().path();
        let mut bytes = fs::read(&p).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0x01;
        fs::write(&p, bytes).unwrap();
        tampered_any = true;
    }
    assert!(tampered_any);
    let archive_tamper =
        OfflineArchive::open(&dir_tamper.path().display().to_string(), None, None).unwrap();
    assert!(matches!(
        archive_tamper.verify_shard(NamespaceId::Albums, sid_rec),
        Err(ReaderError::Format(AtlasFormatError::BlobHashMismatch))
    ));

    // 4) verify_shard catches bad binary id/dur_ds cells (medium_pos == 0)
    let mut b_dur = MiniArchiveBuilder::new();
    let durs = vec![2400u16, 1800, 3100, 2950];
    let dur_key = DurCellKey::from_durs_ds(&durs).unwrap();
    let (mut dur_body, _) = encode_dur_cell(
        4,
        vec![DurEntry {
            rg_uuid: parse_uuid_bytes(RG_MAIN).unwrap(),
            rel_uuid: parse_uuid_bytes(REL_MAIN).unwrap(),
            medium_pos: 1,
            durs_ds: durs,
        }],
    )
    .unwrap();
    dur_body[3 + 32] = 0;
    dur_body[3 + 33] = 0;
    let dur_key_bytes = dur_key.to_bytes().to_vec();
    b_dur.add_inline(NamespaceId::IdDurDs, dur_key_bytes.clone(), dur_body);
    let dir_dur = b_dur.finish();
    let archive_dur =
        OfflineArchive::open(&dir_dur.path().display().to_string(), None, None).unwrap();
    let sid_dur = shard_id(&dur_key_bytes, N_SHARDS).unwrap();
    assert!(matches!(
        archive_dur.verify_shard(NamespaceId::IdDurDs, sid_dur),
        Err(ReaderError::Format(AtlasFormatError::InvalidDurCell(_)))
    ));
}

#[cfg(feature = "cli")]
#[test]
fn cli_verify_inspect_and_bench_pristine_smoke() {
    use std::process::Command;

    fn write_json(path: &std::path::Path, val: &serde_json::Value) {
        fs::write(path, serde_json::to_vec_pretty(val).unwrap()).unwrap();
    }

    let dir = build_fixture_archive();
    let bin = env!("CARGO_BIN_EXE_atlas-reader");

    // 1) verify --all
    let out = Command::new(bin)
        .args(["verify", &dir.path().display().to_string(), "--all"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "verify failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.starts_with("OK gen=2026-12"));

    // 2) inspect --album
    let out = Command::new(bin)
        .args([
            "inspect",
            &dir.path().display().to_string(),
            "--album",
            &format!("m:{RG_MAIN}"),
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("Northern Lanterns"));

    // 3) bench-pristine on invented JSON fixtures
    let bench_dir = TempDir::new().unwrap();
    let folders_path = bench_dir.path().join("folders.json");
    let discids_path = bench_dir.path().join("discids.json");
    let result_path = bench_dir.path().join("result.json");

    write_json(
        &folders_path,
        &serde_json::json!([
            {
                "folder": "invented_001",
                "n_tracks": 4,
                "durations_ms": [240000, 180000, 310000, 295000],
                "artist": "Glass Harbor",
                "album": "Northern Lanterns",
                "barcodes": [],
                "known_rg": RG_MAIN
            }
        ]),
    );
    write_json(
        &discids_path,
        &serde_json::json!({
            "by_folder_idx": {
                "0": {
                    "discs": [{
                        "disc_id": "AAECAwQFBgcICQoLDA0ODxAREhM-",
                        "audio_exact": true,
                        "provisional": false
                    }],
                    "cue_barcodes": []
                }
            }
        }),
    );

    let out = Command::new(bin)
        .args([
            "bench-pristine",
            &dir.path().display().to_string(),
            "--folders",
            &folders_path.display().to_string(),
            "--discids",
            &discids_path.display().to_string(),
            "--out",
            &result_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "bench-pristine failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&fs::read(&result_path).unwrap()).unwrap();
    assert_eq!(report["known_folders"], 1);
    assert_eq!(report["known_auto_correct"], 1);
    assert_eq!(report["known_auto_false"], 0);

    // 4) bench-absent CLI smoke test (Present + Absent + tc == 3 recall lift)
    let absent_folders = bench_dir.path().join("absent_folders.json");
    let absent_out = bench_dir.path().join("absent_report.json");
    write_json(
        &absent_folders,
        &serde_json::json!([
            {
                "n_tracks": 4,
                "durations_ms": [240000, 180000, 310000, 295000],
                "artist": "Glass Harbor",
                "album": "Northern Lanterns",
                "barcodes": ["0012345678905"],
                "known_rg": RG_MAIN
            },
            {
                "n_tracks": 3,
                "durations_ms": [190000, 230000, 275000],
                "artist": "Unknown Band",
                "album": "Untitled Three",
                "barcodes": [],
                "known_rg": RG_EP
            }
        ]),
    );
    let out = Command::new(bin)
        .args([
            "bench-absent",
            "--archive",
            &dir.path().display().to_string(),
            "--folders",
            &absent_folders.display().to_string(),
            "--discids",
            &discids_path.display().to_string(),
            "--out",
            &absent_out.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "bench-absent failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let absent_rep: serde_json::Value =
        serde_json::from_slice(&fs::read(&absent_out).unwrap()).unwrap();
    assert_eq!(absent_rep["present"]["known_folders"], 2);
    assert_eq!(absent_rep["present"]["exhaustive_recall"], 2);
    assert_eq!(absent_rep["present"]["tc3_known_folders"], 1);
    assert_eq!(absent_rep["present"]["tc3_recalled_by_dur"], 1);
    assert_eq!(absent_rep["present"]["tc3_exclusive_recall_lift"], 1);
    assert_eq!(absent_rep["absent"]["known_folders"], 2);
}

#[cfg(feature = "cli")]
#[test]
fn cli_verify_fails_on_a_damaged_and_on_a_missing_shard() {
    let sid = N_SHARDS - 1;
    let shard = shard_rel_path(GEN_ID, NamespaceId::People, sid).unwrap();
    let assert_verify_names_the_shard = |dir: &TempDir| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_atlas-reader"))
            .args(["verify", &dir.path().display().to_string(), "--all"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success());
        assert!(
            stderr.contains(&format!("people shard {sid:05x}")),
            "{stderr}"
        );
    };

    let damaged = build_fixture_archive();
    let path = damaged.path().join(&shard);
    let mut raw = fs::read(&path).unwrap();
    *raw.last_mut().unwrap() ^= 0x01;
    fs::write(&path, raw).unwrap();
    assert_verify_names_the_shard(&damaged);

    let missing = build_fixture_archive();
    fs::remove_file(missing.path().join(&shard)).unwrap();
    assert_verify_names_the_shard(&missing);
}

#[test]
fn retrieve_candidates_ties_tc3_hidden_rg_and_stage4_tc_guard() {
    let dir = build_fixture_archive();
    let archive = OfflineArchive::open(&dir.path().display().to_string(), None, None).unwrap();
    let opts = IdentifyOptions::default();

    // 1. Exhaustive retrieval preserves ties across all stages without short-circuiting.
    let q_multi = FolderQuery {
        n_tracks: 4,
        durations_ms: vec![240_000, 180_000, 310_000, 295_000],
        artist: "Glass Harbor".into(),
        album: "Northern Lanterns".into(),
        barcodes: vec!["0012345678905".into()],
        disc_ids: vec![DiscIdInput {
            disc_id: encode_discid(&[0x55u8; 20]),
            audio_exact: true,
            provisional: false,
        }],
    };
    let ret = retrieve_candidates(&archive, &q_multi, &opts).unwrap();
    assert!(ret.stage1_discid.tied);
    assert_eq!(ret.stage1_discid.candidates.len(), 2);
    assert!(ret.stage2_barcode.tied);
    assert_eq!(ret.stage2_barcode.candidates.len(), 2);
    assert_eq!(ret.stage3a_dur.candidates.len(), 1);
    assert!(ret.stage4_title.tied);
    assert_eq!(ret.stage4_title.candidates.len(), 2);

    // 2. Absent-mode `hidden_rg` hides `m:{RG_MAIN}` from EVERY stage.
    let hidden =
        retrieve_candidates_with_hidden_rg(&archive, &q_multi, &opts, Some(RG_MAIN)).unwrap();
    let main_key = format!("m:{RG_MAIN}");
    assert!(!hidden.all_candidates.contains(&main_key));
    assert!(
        hidden
            .stage1_discid
            .candidates
            .iter()
            .all(|c| c.rg != RG_MAIN)
    );
    assert!(
        hidden
            .stage2_barcode
            .candidates
            .iter()
            .all(|c| c.id != main_key)
    );
    assert!(hidden.stage3a_dur.candidates.is_empty());
    assert!(
        hidden
            .stage4_title
            .candidates
            .iter()
            .all(|c| c.id != main_key)
    );

    // 3. `tc == 3` duration retrieval surfaces candidate in `stage3a_dur`, NEVER auto-attaches
    //    and NEVER causes `Stage3DurXTitle` auto-attach or breaks title ambiguity.
    let q_tc3 = FolderQuery {
        n_tracks: 3,
        durations_ms: vec![190_000, 230_000, 275_000],
        ..FolderQuery::default()
    };
    let ret_tc3 = retrieve_candidates(&archive, &q_tc3, &opts).unwrap();
    assert_eq!(ret_tc3.stage3a_dur.candidates.len(), 1);
    assert_eq!(ret_tc3.stage3a_dur.candidates[0].rg, RG_EP);
    assert!(!ret_tc3.stage3a_dur.candidates[0].score.can_auto_attach());
    let out_tc3 = identify_folder(&archive, &q_tc3, opts).unwrap();
    assert_eq!(out_tc3.chosen_rg.as_deref(), Some(RG_EP));
    assert!(!out_tc3.auto_attach);

    // 3a. `q_tc3` with matching artist + album (`Harbor Echoes`) MUST NOT produce
    //     `Stage3DurXTitle`; Stage 4 handles it under its own policy.
    let q_tc3_title = FolderQuery {
        n_tracks: 3,
        durations_ms: vec![190_000, 230_000, 275_000],
        artist: "Glass Harbor".into(),
        album: "Harbor Echoes".into(),
        ..FolderQuery::default()
    };
    let out_tc3_title = identify_folder(&archive, &q_tc3_title, opts).unwrap();
    assert_eq!(out_tc3_title.chosen_rg.as_deref(), Some(RG_EP));
    assert_ne!(out_tc3_title.stage, IdentifyStage::Stage3DurXTitle);
    assert_eq!(out_tc3_title.stage, IdentifyStage::Stage4TitleTcUnique);
    assert!(out_tc3_title.auto_attach);

    //     When Stage 4 itself disagrees on track count (`n_tracks: 11`), the 3-track
    //     duration hit MUST NOT cause `Stage3DurXTitle` auto-attach either.
    let q_tc3_title_mismatch = FolderQuery {
        n_tracks: 11,
        durations_ms: vec![190_000, 230_000, 275_000],
        artist: "Glass Harbor".into(),
        album: "Harbor Echoes".into(),
        ..FolderQuery::default()
    };
    let out_tc3_mismatch = identify_folder(&archive, &q_tc3_title_mismatch, opts).unwrap();
    assert_eq!(out_tc3_mismatch.chosen_rg.as_deref(), Some(RG_EP));
    assert_eq!(out_tc3_mismatch.stage, IdentifyStage::Stage4TitleUnique);
    assert!(!out_tc3_mismatch.auto_attach);

    // 3b. Two title candidates (`Twin Three Track`) + one 3-track duration hit (`RG_EP`):
    //     3-track duration MUST NOT break title ambiguity to auto-attach.
    let q_tc3_ambig_title = FolderQuery {
        n_tracks: 3,
        durations_ms: vec![190_000, 230_000, 275_000],
        artist: "Glass Harbor".into(),
        album: "Twin Three Track".into(),
        ..FolderQuery::default()
    };
    let ret_tc3_ambig = retrieve_candidates(&archive, &q_tc3_ambig_title, &opts).unwrap();
    assert_eq!(ret_tc3_ambig.stage3a_dur.candidates.len(), 1);
    assert_eq!(ret_tc3_ambig.stage4_title.candidates.len(), 2);
    let out_tc3_ambig = identify_folder(&archive, &q_tc3_ambig_title, opts).unwrap();
    assert_eq!(out_tc3_ambig.stage, IdentifyStage::Stage4TitleAmbigTop1);
    assert!(!out_tc3_ambig.auto_attach);

    // 5. Absent-mode `hidden_rg` hiding the sole RG in `id/discid` exercises `id/cdstubs`.
    let q_disc_both = FolderQuery {
        n_tracks: 3,
        disc_ids: vec![DiscIdInput {
            disc_id: encode_discid(&[0x66u8; 20]),
            audio_exact: true,
            provisional: false,
        }],
        ..FolderQuery::default()
    };
    let present_both = retrieve_candidates(&archive, &q_disc_both, &opts).unwrap();
    assert_eq!(present_both.stage1_discid.candidates.len(), 1);
    assert!(present_both.stage1_discid.cdstub_hint.is_none());

    let absent_both =
        retrieve_candidates_with_hidden_rg(&archive, &q_disc_both, &opts, Some(RG_MAIN)).unwrap();
    assert!(absent_both.stage1_discid.candidates.is_empty());
    let hint = absent_both
        .stage1_discid
        .cdstub_hint
        .as_ref()
        .expect("cdstub fallback should trigger when filtered DiscID candidates are empty");
    assert_eq!(hint.a, "Glass Harbor");
    assert_eq!(hint.t, "Harbor Echoes");
    assert_eq!(absent_both.effective_artist, "Glass Harbor");
    assert_eq!(absent_both.effective_album, "Harbor Echoes");

    // 4. Stage 4 uncorroborated track-count conflict (folder n_tracks=11 vs candidate tc=[3]):
    //    `TrackCountGuarded` (and `identify_folder`) MUST NOT auto-attach,
    //    while `Uncorroborated` attaches it, wrongly.
    let q_tc_conflict = FolderQuery {
        n_tracks: 11,
        artist: "Glass Harbor".into(),
        album: "Harbor Echoes".into(),
        ..FolderQuery::default()
    };
    let ret_conf = retrieve_candidates(&archive, &q_tc_conflict, &opts).unwrap();
    assert_eq!(ret_conf.stage4_title.candidates.len(), 1);
    assert!(!ret_conf.stage4_title.candidates[0].tc_exact);

    let guarded = decide_from_retrieval(
        &archive,
        &q_tc_conflict,
        &ret_conf,
        opts,
        Stage4AutoAttachPolicy::TrackCountGuarded,
        None,
    )
    .unwrap();
    assert!(!guarded.auto_attach);
    assert!(
        !identify_folder(&archive, &q_tc_conflict, opts)
            .unwrap()
            .auto_attach
    );

    let unguarded = decide_from_retrieval(
        &archive,
        &q_tc_conflict,
        &ret_conf,
        opts,
        Stage4AutoAttachPolicy::Uncorroborated,
        None,
    )
    .unwrap();
    assert!(unguarded.auto_attach);
}

#[test]
fn render_follows_dm_and_dr_redirects_guards_cycles_and_preserves_role_scopes() {
    let dir = build_fixture_archive();
    let archive = OfflineArchive::open(&dir.path().display().to_string(), None, None).unwrap();

    // 1. Explicit `dm:` redirect resolves to `m:{RG_MAIN}`
    let dm_card = render_album_card(&archive, "dm:555").unwrap();
    assert!(dm_card.contains(&format!("Key:   m:{RG_MAIN}")));
    assert!(dm_card.contains("Northern Lanterns"));
    assert!(dm_card.contains("Credits (diagnostic summary;"));

    // 2. Derived `dr:` redirect chains through `gid_redirects` to `m:{RG_MAIN}`
    let dr_card = render_album_card(&archive, "dr:456").unwrap();
    assert!(dr_card.contains(&format!("Key:   m:{RG_MAIN}")));
    assert!(dr_card.contains("Northern Lanterns"));

    // 3. Cyclic redirects return `ReaderError::RedirectLoop` instead of looping forever
    assert!(matches!(
        render_album_card(&archive, "dm:9001"),
        Err(ReaderError::RedirectLoop(_))
    ));

    // 4. Per-role track scopes stay separate: guitar on track 0 + piano on track 1
    //    must NEVER be conflated into one unioned `[guitar, piano] (tracks: track0, track1)` line.
    let mut b = MiniArchiveBuilder::new();
    let rg_scoped = "eeeeeeee-2222-3333-4444-555555555555";
    let person_mb = "ffffffff-1111-2222-3333-444444444444";
    let scoped_album = serde_json::json!({
        "k": "mb",
        "t": "Scoped Roles Test",
        "mb_p": {
            "R": ["instrument: guitar", "instrument: piano"],
            "a": [],
            "c": {"l": [[0, [0]], [0, [1]]]},
            "cr": {"l": [[0], [1]]},
            "format_version": 1,
            "l": [[["track zero", 0], ["track one", 1]]],
            "norm_version": 1,
            "p": [[person_mb, "Taylor Quinn", []]],
            "r": [],
            "rr": []
        },
        "dc_p": {
            "R": ["Guitar", "Piano"],
            "a": [],
            "e": [[0, 0, 1]],
            "format_version": 1,
            "norm_version": 1,
            "p": [["901", "Jordan Vale", []]],
            "s": [{"l": [[0, [0]], [0, [1]]]}],
            "sr": [{"l": [[0], [1]]}],
            "t": [["track zero", "track one"]]
        }
    });
    b.add_inline(
        NamespaceId::Albums,
        format!("m:{rg_scoped}").into_bytes(),
        serde_json::to_vec(&scoped_album).unwrap(),
    );
    let scoped_dir = b.finish();
    let scoped_archive =
        OfflineArchive::open(&scoped_dir.path().display().to_string(), None, None).unwrap();
    let card = render_album_card(&scoped_archive, &format!("m:{rg_scoped}")).unwrap();

    assert!(card.contains("Credits (diagnostic summary;"));
    assert!(card.contains("- Taylor Quinn [instrument: guitar] (tracks: track zero) [MB]"));
    assert!(card.contains("- Taylor Quinn [instrument: piano] (tracks: track one) [MB]"));
    assert!(card.contains("- Jordan Vale [Guitar] (tracks: track zero) [DC]"));
    assert!(card.contains("- Jordan Vale [Piano] (tracks: track one) [DC]"));
    assert!(!card.contains("[instrument: guitar, instrument: piano]"));
    assert!(!card.contains("[Guitar, Piano]"));
}

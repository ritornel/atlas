#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{Cursor, ErrorKind, Write};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use atlas_compiler::bench_churn::{BenchChurnConfig, BenchChurnReport, run_bench_churn};
use atlas_compiler::builders::acousticbrainz::{
    aggregate_ab_records, build_acousticbrainz, decode_ab_row_27b,
};
use atlas_compiler::builders::albums::{
    TAG_DC_DERIVED_LINK, TAG_DC_MASTER_META, TAG_DC_PART_CREDIT, TAG_DC_PART_RELEASE,
    TAG_DC_PART_TRACK, TAG_MB_HEADER, TAG_MB_PART_ACN, TAG_MB_PART_REL, TAG_MB_PART_REL_REL,
    TAG_MB_PART_TRACK, assemble_album_from_frags, build_albums_with_shards,
};
use atlas_compiler::builders::barcode::build_barcode_with_shards;
use atlas_compiler::builders::credits_telemetry::{
    encode_separate_vs_shared_p_pair, encode_two_cluster_fallback,
};
use atlas_compiler::builders::derived_links::{
    DerivedCandidate, DerivedLinksMap, LinkOverrides, OverrideValidationContext,
    TIER_EXACT_TITLE_TRACKS, TIER_LINK_STEP, TIER_OVERRIDE_FORCE, compute_derived_links,
    match_derived_link_candidates, match_derived_link_candidates_with_context,
};
use atlas_compiler::builders::link_keys::{Keys, letters};
use atlas_compiler::builders::link_steps::LEFT_OUT;
use atlas_compiler::builders::muziekweb::build_muziekweb;
use atlas_compiler::builders::people::build_people_with_shards;
use atlas_compiler::builders::redirects::build_redirects_with_shards;
use atlas_compiler::builders::title::build_title_with_shards;
use atlas_compiler::census::{BuildCensusReport, observe_album_census, observe_person_census};
use atlas_compiler::code_link_verdicts::{CodeLinkVerdicts, Ruling, Verdict, entry_key};
use atlas_compiler::code_links::{Backing, Card, Print, TrackList, code_link_backing};
use atlas_compiler::discogs_xml::{
    ParsedDiscogsCredit, ParsedDiscogsRelease, ParsedDiscogsTrack, parse_discogs_duration_ms,
    parse_discogs_year_str, stream_discogs_artists_xml, stream_discogs_releases_xml,
};
use atlas_compiler::error::CompilerError;
use atlas_compiler::frag_io::{put_i32, put_str, put_u8, put_u32, read_bucket_frags};
use atlas_compiler::helpers::{
    MAX_URL_BYTES_EMIT, UrlClassification, UrlFilterCounts, classify_mb_artist_url_detailed,
    classify_mb_rg_url_detailed, drain_to_eof, open_gz_file, read_exact_or_clean_eof, sha256_file,
    write_atomic,
};
use atlas_compiler::link_log::LinkLog;
use atlas_compiler::lookups::{LookupNeeds, SharedLookups, load_wikidata_tsv_with_pairs};
use atlas_compiler::pg::{
    PgClient, parse_pg_complete_i64_array, parse_pg_copy_text_line, parse_pg_i64_array,
    parse_pg_text_array, unescape_pg_copy_field,
};
use atlas_compiler::set_credits::{
    SetAlbum, SetLink, Track, align, keep_set_credits, load_set_links,
};
use atlas_compiler::shard_writer::{BlobStore, NamespacePartitioner};
use atlas_compiler::{CompileConfig, parse_namespace_list, run_code_links, run_compile};
use atlas_credits::people_dc::derive_people_dc;
use atlas_credits::{
    BuildOptions, DiscogsCreditRow, DiscogsPart, DiscogsReleaseRow, DiscogsSelector,
    DiscogsTrackRow, FORMAT_VERSION, MbPart, NORM_VERSION, SourceTables, build_discogs_part,
};
use atlas_format::caps::{
    ATLAS_UNICODE_VERSION, CLIENT_MAX_SCHEMA, CorpusCensus, MAX_CREDITS_PARSE, MAX_KEY_BYTES_PARSE,
    MAX_OVERFLOW_PAGE_RAW_BYTES, MAX_TRACKS_PARSE, OVERFLOW_RECORD_THRESHOLD_BYTES,
};
use atlas_format::codec::ObjectClass;
use atlas_format::dur_ds::{
    DurCellKey, DurEntry, decode_dur_cell, encode_dur_cell, parse_uuid_bytes,
};
use atlas_format::manifest::{BlobMeta, Manifest, NamespaceMeta};
use atlas_format::normalize::title_index_keys;
use atlas_format::records::{
    AcousticBrainzRecord, AlbumRecord, BarcodeRecord, DerivedLink, MuziekwebRecord, PersonRecord,
    RedirectRecord, TitleRecord, validate_namespace_record,
};
use atlas_format::registry::NamespaceId;
use atlas_format::sentinels::MB_THEATRE;
use atlas_format::shard::{RecordKind, parse_overflow_stub, parse_shard_records};
use atlas_reader::OfflineArchive;
use bzip2::write::BzEncoder;
use flate2::Compression;
use flate2::write::GzEncoder;
use serde_json::json;

/// Puts a stand-in for `psql` in `dir`, which answers with the rows of the first rule whose
/// text is in the query. It is a link, since Linux does not run a file that is open for writing,
/// and another test may start a process while this one writes.
fn write_mock_psql(dir: &Path, rules: &[(&str, &str)]) -> PathBuf {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/mock_psql.py");
    let psql = dir.join("psql");
    let linked = symlink(script, &psql);
    assert!(linked.is_ok(), "{linked:?}");
    write_rules(&dir.join("psql.json"), rules);
    psql
}

fn write_rules(path: &Path, rules: &[(&str, &str)]) {
    let rules = serde_json::to_vec(rules).unwrap_or_default();
    assert!(fs::write(path, rules).is_ok());
}

fn write_gz(path: &Path, content: &[u8]) {
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    assert!(enc.write_all(content).is_ok());
    let gz_bytes = enc.finish().ok();
    assert!(gz_bytes.is_some());
    if let Some(bytes) = gz_bytes {
        assert!(fs::write(path, bytes).is_ok());
    }
}

#[test]
fn test_pg_copy_text_unescaping_and_arrays() {
    assert_eq!(unescape_pg_copy_field(r"\N"), None);
    assert_eq!(
        unescape_pg_copy_field(r"hello\tworld\nline2\r\n\\slash\b\f\v"),
        Some("hello\tworld\nline2\r\n\\slash\x08\x0c\x0b".to_owned())
    );
    assert_eq!(unescape_pg_copy_field(r"\101\x42"), Some("AB".to_owned()));

    let row = parse_pg_copy_text_line("42\tExample\\tTitle\t\\N\ttrue");
    assert_eq!(row.len(), 4);
    assert_eq!(row.opt_i32(0), Some(42));
    assert_eq!(row.opt_str(1), Some("Example\tTitle"));
    assert_eq!(row.opt_str(2), None);
    assert_eq!(row.opt_bool(3), Some(true));

    assert_eq!(
        parse_pg_text_array(r#"{Rock,"Post-Rock, Ambient","Quote \"Here\"",NULL}"#),
        vec![
            "Rock".to_owned(),
            "Post-Rock, Ambient".to_owned(),
            "Quote \"Here\"".to_owned(),
        ]
    );
    assert_eq!(
        parse_pg_i64_array("{180000,245500,310000}"),
        vec![180_000, 245_500, 310_000]
    );
}

#[test]
fn test_eof_drained_gzip_rejects_truncated_stream() {
    let tmp = tempfile::tempdir().ok();
    assert!(tmp.is_some());
    let Some(tmp) = tmp else { return };

    let valid_path = tmp.path().join("valid.gz");
    let payload = b"<releases><release id=\"1\"></release></releases>";
    write_gz(&valid_path, payload);

    // Valid stream drains cleanly to EOF.
    let r_ok = open_gz_file(&valid_path);
    assert!(r_ok.is_ok());
    if let Ok(r) = r_ok {
        assert!(drain_to_eof(r, &valid_path).is_ok());
    }

    // Truncated stream (drop trailing 6 bytes of CRC32/ISIZE footer) MUST fail.
    let mut raw = fs::read(&valid_path).unwrap_or_default();
    assert!(raw.len() > 10);
    raw.truncate(raw.len() - 6);
    let trunc_path = tmp.path().join("truncated.gz");
    assert!(fs::write(&trunc_path, &raw).is_ok());

    let r_bad = open_gz_file(&trunc_path);
    assert!(r_bad.is_ok());
    if let Ok(r) = r_bad {
        assert!(drain_to_eof(r, &trunc_path).is_err());
    }

    // Also verify Discogs XML release streamer rejects truncated gzip even after </releases>.
    let res = stream_discogs_releases_xml(&trunc_path, |_| Ok(()));
    assert!(res.is_err());
}

#[test]
fn test_dict_training_single_and_chunked_overflow_roundtrip_with_reader() {
    let tmp = tempfile::tempdir().ok();
    assert!(tmp.is_some());
    let Some(tmp) = tmp else { return };
    let out_dir = tmp.path().join("out");
    let work_dir = tmp.path().join("work");
    let gen_id = "2026-12";

    let blob_store = BlobStore::new(&out_dir).ok();
    assert!(blob_store.is_some());
    let Some(blob_store) = blob_store else { return };

    // Use 16 shards for fast exhaustive test while exercising full RMA1 + dict + overflow.
    let part = NamespacePartitioner::create(NamespaceId::Albums, &work_dir, Some(16)).ok();
    assert!(part.is_some());
    let Some(mut part) = part else { return };

    // 1. Insert 200 normal album records (enough sample bytes for real 64 KiB dict training).
    let mut normal_keys = Vec::new();
    for i in 0..200u32 {
        let key = format!("m:00000000-0000-0000-0000-{i:012x}");
        let rec = AlbumRecord {
            k: "mb".into(),
            t: format!("Synthetic Studio Album Number {i} With Repeated Metadata Vocabulary"),
            y: Some(1995 + (i % 30) as i32),
            pt: Some("Album".into()),
            g: vec!["Electronic".into(), "Ambient".into()],
            s: vec!["IDM".into(), "Downtempo".into()],
            ..AlbumRecord::default()
        };
        let body = serde_json::to_vec(&rec).unwrap_or_default();
        assert!(part.push(key.as_bytes(), &body).is_ok());
        normal_keys.push((key, rec));
    }

    // 2. Insert a single-blob overflow record (> 48_000 B, <= 1 MiB).
    let single_ov_key = "m:11111111-1111-1111-1111-111111111111".to_owned();
    let single_ov_rec = AlbumRecord {
        k: "mb".into(),
        t: "Single Overflow Album".into(),
        g: (0..2_600)
            .map(|i| format!("synthetic-genre-tag-{i:05}-padding"))
            .collect(),
        ..AlbumRecord::default()
    };
    let single_ov_body = serde_json::to_vec(&single_ov_rec).unwrap_or_default();
    assert!(single_ov_body.len() > OVERFLOW_RECORD_THRESHOLD_BYTES);
    assert!(single_ov_body.len() <= MAX_OVERFLOW_PAGE_RAW_BYTES);
    assert!(part.push(single_ov_key.as_bytes(), &single_ov_body).is_ok());

    // 3. Insert a chunked multi-page overflow record (> 1 MiB, <= 16 MiB).
    let chunked_ov_key = "m:22222222-2222-2222-2222-222222222222".to_owned();
    let chunked_ov_rec = AlbumRecord {
        k: "mb".into(),
        t: "Chunked Overflow Album".into(),
        g: (0..38_000)
            .map(|i| format!("synthetic-chunked-genre-entry-{i:06}"))
            .collect(),
        ..AlbumRecord::default()
    };
    let chunked_ov_body = serde_json::to_vec(&chunked_ov_rec).unwrap_or_default();
    assert!(chunked_ov_body.len() > MAX_OVERFLOW_PAGE_RAW_BYTES);
    assert!(
        part.push(chunked_ov_key.as_bytes(), &chunked_ov_body)
            .is_ok()
    );

    let fin = part.finalize(&out_dir, gen_id, 3, &blob_store, CorpusCensus::default());
    assert!(fin.is_ok());
    let Ok((ns_meta, ns_stats, census)) = fin else {
        return;
    };

    // Dict MUST have been trained and recorded with nonzero dict_id.
    assert!(ns_meta.dict.is_some());
    assert_eq!(census.overflow_records_single, 1);
    assert_eq!(census.overflow_records_chunked, 1);
    assert!(census.max_overflow_pages >= 2);
    assert_eq!(ns_stats.record_count, 202);

    // Emit manifest.json and verify with `atlas-reader::OfflineArchive`.
    let mut namespaces = BTreeMap::new();
    namespaces.insert(NamespaceId::Albums.as_u16().to_string(), ns_meta.clone());
    let manifest = Manifest {
        schema_version: CLIENT_MAX_SCHEMA,
        generation_id: gen_id.to_owned(),
        unicode_version: ATLAS_UNICODE_VERSION.to_owned(),
        created_at_unix: 1_796_083_200,
        namespaces,
        blobs: BTreeMap::new(),
        changed_in_gen: None,
    };
    let m_bytes = serde_json::to_vec_pretty(&manifest).unwrap_or_default();
    let gen_dir = out_dir.join("v1").join(gen_id);
    assert!(write_atomic(&gen_dir.join("manifest.json"), &m_bytes).is_ok());

    let archive = OfflineArchive::open(out_dir.to_str().unwrap_or(""), Some(gen_id), None);
    assert!(archive.is_ok());
    let Ok(archive) = archive else { return };

    // Verify manifest dicts and EVERY shard (including empty ones if any).
    let blobs_ok = archive.verify_manifest_blobs();
    assert!(blobs_ok.is_ok());
    let mut ledger_expected: BTreeSet<String> = BTreeSet::new();
    if let Some(ref d) = ns_meta.dict {
        ledger_expected.insert(d.blake3.clone());
    }

    for sid in 0..ns_meta.n_shards {
        let st = archive.verify_shard(NamespaceId::Albums, sid);
        assert!(st.is_ok(), "shard {sid} failed verify: {st:?}");
        if let Ok((raw, _)) = archive.load_verified_shard(NamespaceId::Albums, sid)
            && let Ok(recs) = parse_shard_records(&raw, Some((sid, ns_meta.n_shards)))
        {
            for r in recs {
                if r.kind == RecordKind::Overflow
                    && let Ok(stub) = parse_overflow_stub(r.body)
                {
                    match stub {
                        atlas_format::shard::OverflowStub::Single { blake3_hex, .. } => {
                            ledger_expected.insert(blake3_hex);
                        }
                        atlas_format::shard::OverflowStub::Chunked { pages, .. } => {
                            for (_, h) in pages {
                                ledger_expected.insert(h);
                            }
                        }
                    }
                }
            }
        }
    }

    // Transitive blob ledger MUST contain every dict hash + every single/chunked overflow hash.
    let actual_ledger: BTreeSet<String> = blob_store.sorted_hashes().into_iter().collect();
    assert_eq!(actual_ledger, ledger_expected);

    // Round-trip normal, single-overflow, and chunked-overflow records through `OfflineArchive`.
    let got_normal =
        archive.get_json::<AlbumRecord>(NamespaceId::Albums, normal_keys[7].0.as_bytes());
    assert_eq!(got_normal.ok().flatten(), Some(normal_keys[7].1.clone()));

    let got_single = archive.get_json::<AlbumRecord>(NamespaceId::Albums, single_ov_key.as_bytes());
    assert_eq!(got_single.ok().flatten(), Some(single_ov_rec));

    let got_chunked =
        archive.get_json::<AlbumRecord>(NamespaceId::Albums, chunked_ov_key.as_bytes());
    assert_eq!(got_chunked.ok().flatten(), Some(chunked_ov_rec));
}

#[test]
fn test_synthetic_muziekweb_acousticbrainz_and_dur_ds_reader_verify() {
    let tmp = tempfile::tempdir().ok();
    assert!(tmp.is_some());
    let Some(tmp) = tmp else { return };
    let out_dir = tmp.path().join("out");
    let work_dir = tmp.path().join("work");
    let gen_id = "2026-12";

    let blob_store = BlobStore::new(&out_dir).ok();
    assert!(blob_store.is_some());
    let Some(blob_store) = blob_store else { return };

    // 1. Synthetic Muziekweb flat_full.nt.gz with 4-lang genre & linked album.
    let rg_uuid = "11111111-2222-3333-4444-555555555555";
    let rel_uuid = "66666666-7777-8888-9999-aaaaaaaaaaaa";
    let mut lookups = SharedLookups::default();
    if let (Ok(rg_b), Ok(rel_b)) = (parse_uuid_bytes(rg_uuid), parse_uuid_bytes(rel_uuid)) {
        lookups.mb_rel_gid_to_rg_gid.insert(rel_b, rg_b);
    }

    let mw_base = "https://data.muziekweb.nl/Link/";
    let mw_v = "https://data.muziekweb.nl/vocab/";
    let rdf_t = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
    let skos_p = "http://www.w3.org/2004/02/skos/core#prefLabel";
    let owl_s = "http://www.w3.org/2002/07/owl#sameAs";
    let nt_data = format!(
        "<{mw_base}HFD0012> <{rdf_t}> <{mw_v}Genre> .\n\
         <{mw_base}HFD0012> <{skos_p}> \"Elektronisch\"@nl .\n\
         <{mw_base}HFD0012> <{skos_p}> \"Electronic\"@en .\n\
         <{mw_base}HFD0012> <{skos_p}> \"Électronique\"@fr .\n\
         <{mw_base}HFD0012> <{skos_p}> \"Elektronisch\"@de .\n\
         <{mw_base}M00000123456> <{skos_p}> \"Synthetic Artist\"@nl .\n\
         <{mw_base}JK123456> <{rdf_t}> <{mw_v}Album> .\n\
         <{mw_base}JK123456> <{owl_s}> <https://musicbrainz.org/release/{rel_uuid}> .\n\
         <{mw_base}JK123456> <{mw_v}genre> <{mw_base}HFD0012> .\n\
         <{mw_base}JK123456> <{mw_v}performer> <{mw_base}M00000123456> .\n"
    );
    let mw_path = tmp.path().join("flat_full.nt.gz");
    write_gz(&mw_path, nt_data.as_bytes());

    let mw_out = build_muziekweb(
        &mw_path,
        &lookups,
        &out_dir,
        &work_dir,
        gen_id,
        3,
        &blob_store,
    );
    assert!(mw_out.is_ok());
    let Ok(mw_out) = mw_out else { return };
    assert!(mw_out.vocab_blob.is_some());

    // 2. Synthetic AcousticBrainz 27-byte rows (`ab_core_rows_27b.bin.zst`).
    let rec_uuid = "bbbbbbbb-cccc-dddd-eeee-ffffffffffff";
    let rec_bytes = parse_uuid_bytes(rec_uuid).unwrap_or([0u8; 16]);
    let mut row27 = [0u8; 27];
    row27[0..16].copy_from_slice(&rec_bytes);
    row27[16..18].copy_from_slice(&1224u16.to_le_bytes()); // 122.4 BPM
    row27[18] = (9u8 << 2) | 1u8; // A minor
    row27[19..21].copy_from_slice(&(-860i16).to_le_bytes()); // -8.6 dB
    row27[21..23].copy_from_slice(&341u16.to_le_bytes()); // 3.41
    row27[23..25].copy_from_slice(&118u16.to_le_bytes()); // 1.18
    row27[25..27].copy_from_slice(&425u16.to_le_bytes()); // 4.25

    let (dec_id, dec_rec) = decode_ab_row_27b(&row27);
    assert_eq!(dec_id, rec_bytes);
    assert_eq!(dec_rec.bpm, Some(122.4));
    assert_eq!(dec_rec.key.as_deref(), Some("A"));
    assert_eq!(dec_rec.scale.as_deref(), Some("minor"));
    assert_eq!(dec_rec.loudness, Some(-8.6));

    let ab_path = tmp.path().join("ab_core_rows_27b.bin.zst");
    let ab_comp = zstd::stream::encode_all(&row27[..], 3).unwrap_or_default();
    assert!(fs::write(&ab_path, &ab_comp).is_ok());

    let ab_out = build_acousticbrainz(
        &ab_path,
        None,
        None,
        &out_dir,
        &work_dir,
        gen_id,
        3,
        &blob_store,
    );
    assert!(ab_out.is_ok());
    let Ok((ab_meta, _ab_stats, _ab_census)) = ab_out else {
        return;
    };

    // 3. Synthetic binary `id/dur_ds` with > 255 tracks (300 tracks, widened u16!).
    let dur_part = NamespacePartitioner::create(NamespaceId::IdDurDs, &work_dir, Some(8)).ok();
    assert!(dur_part.is_some());
    let Some(mut dur_part) = dur_part else { return };
    let durs_300: Vec<u16> = (0..300u16).map(|i| 1800 + (i % 50)).collect();
    let cell_key = DurCellKey::from_durs_ds(&durs_300).ok();
    assert!(cell_key.is_some());
    let Some(cell_key) = cell_key else { return };
    let entry = DurEntry {
        rg_uuid: parse_uuid_bytes(rg_uuid).unwrap_or([0u8; 16]),
        rel_uuid: parse_uuid_bytes(rel_uuid).unwrap_or([0u8; 16]),
        medium_pos: 300,
        durs_ds: durs_300.clone(),
    };
    let encoded_cell = encode_dur_cell(300, vec![entry.clone()]).ok();
    assert!(encoded_cell.is_some());
    let Some((cell_body, trunc)) = encoded_cell else {
        return;
    };
    assert!(!trunc);
    assert!(dur_part.push(&cell_key.to_bytes(), &cell_body).is_ok());
    let dur_fin = dur_part.finalize(&out_dir, gen_id, 3, &blob_store, CorpusCensus::default());
    assert!(dur_fin.is_ok());
    let Ok((dur_meta, _, _)) = dur_fin else {
        return;
    };

    // Write manifest & verify via `OfflineArchive`.
    let mut namespaces: BTreeMap<String, NamespaceMeta> = BTreeMap::new();
    namespaces.insert(
        NamespaceId::Layer2Muziekweb.as_u16().to_string(),
        mw_out.meta,
    );
    namespaces.insert(
        NamespaceId::Layer2AcousticBrainz.as_u16().to_string(),
        ab_meta,
    );
    namespaces.insert(NamespaceId::IdDurDs.as_u16().to_string(), dur_meta);

    let mut blobs: BTreeMap<String, BlobMeta> = BTreeMap::new();
    if let Some(v) = mw_out.vocab_blob {
        blobs.insert("vocab_mw_genres".into(), v);
    }

    let manifest = Manifest {
        schema_version: CLIENT_MAX_SCHEMA,
        generation_id: gen_id.to_owned(),
        unicode_version: ATLAS_UNICODE_VERSION.to_owned(),
        created_at_unix: 1_796_083_200,
        namespaces,
        blobs,
        changed_in_gen: None,
    };
    let m_bytes = serde_json::to_vec_pretty(&manifest).unwrap_or_default();
    assert!(
        write_atomic(
            &out_dir.join("v1").join(gen_id).join("manifest.json"),
            &m_bytes
        )
        .is_ok()
    );

    let archive = OfflineArchive::open(out_dir.to_str().unwrap_or(""), Some(gen_id), None);
    assert!(archive.is_ok());
    let Ok(archive) = archive else { return };
    assert!(archive.verify_manifest_blobs().is_ok());

    let got_mw = archive
        .get_json::<MuziekwebRecord>(
            NamespaceId::Layer2Muziekweb,
            format!("m:{rg_uuid}").as_bytes(),
        )
        .ok()
        .flatten();
    assert!(got_mw.is_some());
    if let Some(mw) = got_mw {
        assert_eq!(mw.mw_id, "JK123456");
        assert_eq!(mw.genres, vec!["HFD0012"]);
        assert_eq!(mw.performers.len(), 1);
        assert_eq!(mw.performers[0].n, "Synthetic Artist");
    }

    let got_ab = archive
        .get_json::<AcousticBrainzRecord>(
            NamespaceId::Layer2AcousticBrainz,
            format!("rec:{rec_uuid}").as_bytes(),
        )
        .ok()
        .flatten();
    assert_eq!(got_ab, Some(dec_rec));

    let got_dur_raw = archive
        .get_raw(NamespaceId::IdDurDs, &cell_key.to_bytes())
        .ok()
        .flatten();
    assert!(got_dur_raw.is_some());
    if let Some(raw) = got_dur_raw {
        let cell = decode_dur_cell(&cell_key, &raw).ok();
        assert!(cell.is_some());
        if let Some(c) = cell {
            assert_eq!(c.tc, 300);
            assert_eq!(c.entries, vec![entry]);
        }
    }
}

#[test]
fn test_census_headroom_gate_enforcement() {
    let clean = CorpusCensus {
        max_key_bytes_untruncated: 773,
        max_title_candidates_untruncated: 5_644,
        max_credits_untruncated: 5_971,
        max_tracks_untruncated: 1_391,
        max_dur_cell_entries_untruncated: 2_722,
        max_urls_untruncated: 32,
        max_string_bytes_untruncated: 8_000,
        max_url_bytes_untruncated: 256,
        truncated_title_keys: 5,
        ..CorpusCensus::default()
    };
    assert!(clean.check_headroom_gate().is_ok());

    let mut failing = clean;
    failing.max_key_bytes_untruncated = (MAX_KEY_BYTES_PARSE / 2) + 1;
    assert!(failing.check_headroom_gate().is_err());
}

#[test]
fn test_album_finalize_parts_derived_link_census_and_single_master() {
    let key = "m:00000000-0000-0000-0000-000000000001";
    let mut frags: Vec<(u8, Vec<u8>)> = Vec::new();

    // 1. MB Header with rg_id=50, ac_id=7, canonical master dc_m=100.
    let mut hdr = Vec::new();
    put_i32(&mut hdr, 50);
    put_i32(&mut hdr, 7);
    put_str(&mut hdr, "Synthetic Consensus LP");
    put_i32(&mut hdr, 1998);
    put_str(&mut hdr, "Album");
    put_u32(&mut hdr, 100);
    put_str(&mut hdr, "11111111-1111-1111-1111-111111111111");
    frags.push((TAG_MB_HEADER, hdr));

    // MB release, artist credit name, track, and release credit for `mb_p`.
    let mut mb_rel = Vec::new();
    put_i32(&mut mb_rel, 501);
    put_str(&mut mb_rel, "11111111-1111-1111-1111-111111111111");
    put_i32(&mut mb_rel, 7);
    frags.push((TAG_MB_PART_REL, mb_rel));

    let mut mb_acn = Vec::new();
    put_i32(&mut mb_acn, 7);
    put_str(&mut mb_acn, "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa");
    frags.push((TAG_MB_PART_ACN, mb_acn));

    let mut mb_tr = Vec::new();
    put_i32(&mut mb_tr, 501);
    put_u32(&mut mb_tr, 1);
    put_u32(&mut mb_tr, 1);
    put_str(&mut mb_tr, "Opening Signal");
    put_str(&mut mb_tr, "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb");
    put_str(&mut mb_tr, "cccccccc-cccc-cccc-cccc-cccccccccccc");
    frags.push((TAG_MB_PART_TRACK, mb_tr));

    let mut mb_rel_rel = Vec::new();
    put_i32(&mut mb_rel_rel, 501);
    put_str(&mut mb_rel_rel, "producer");
    put_str(&mut mb_rel_rel, "");
    put_str(&mut mb_rel_rel, "dddddddd-dddd-dddd-dddd-dddddddddddd");
    put_str(&mut mb_rel_rel, "Jane Doe");
    put_str(&mut mb_rel_rel, "");
    frags.push((TAG_MB_PART_REL_REL, mb_rel_rel));

    // 2. Canonical master meta (mid = 100) + secondary master meta (mid = 200, ignored).
    let mut m100 = Vec::new();
    put_u8(&mut m100, 1);
    put_u32(&mut m100, 100);
    put_u32(&mut m100, 1001);
    put_str(&mut m100, "Synthetic Consensus LP");
    put_i32(&mut m100, 1998);
    put_u32(&mut m100, 2);
    put_str(&mut m100, "Electronic");
    put_str(&mut m100, "Rock");
    put_u32(&mut m100, 0);
    put_u32(&mut m100, 0);
    frags.push((TAG_DC_MASTER_META, m100));

    let mut m200 = Vec::new();
    put_u8(&mut m200, 1);
    put_u32(&mut m200, 200);
    put_u32(&mut m200, 2001);
    put_str(&mut m200, "Wrong Secondary Master");
    put_i32(&mut m200, 2005);
    put_u32(&mut m200, 1);
    put_str(&mut m200, "Jazz");
    put_u32(&mut m200, 0);
    put_u32(&mut m200, 0);
    frags.push((TAG_DC_MASTER_META, m200));

    // 3. Discogs releases (two editions on master 100), tracks, and credits for `dc_p`.
    for rid in [1001u32, 1002] {
        let mut r = Vec::new();
        put_u32(&mut r, rid);
        put_u32(&mut r, 100);
        put_str(&mut r, "500");
        frags.push((TAG_DC_PART_RELEASE, r));

        let mut tr = Vec::new();
        put_u32(&mut tr, rid);
        put_u32(&mut tr, 1);
        put_str(&mut tr, "1");
        put_str(&mut tr, "Opening Signal");
        frags.push((TAG_DC_PART_TRACK, tr));

        let mut cr = Vec::new();
        put_u32(&mut cr, rid);
        put_str(&mut cr, "");
        put_u32(&mut cr, 10);
        put_str(&mut cr, "Jane Doe (3)");
        put_str(&mut cr, "Producer, Mixed By");
        put_str(&mut cr, "J. Doe");
        frags.push((TAG_DC_PART_CREDIT, cr));
    }

    // Derived-link provenance marker.
    let mut dl = Vec::new();
    put_str(&mut dl, TIER_EXACT_TITLE_TRACKS);
    put_str(&mut dl, "dm:100");
    frags.push((TAG_DC_DERIVED_LINK, dl));

    let frag_refs: Vec<(u8, &[u8])> = frags.iter().map(|(t, b)| (*t, b.as_slice())).collect();
    let res = assemble_album_from_frags(key, &frag_refs, &SharedLookups::default());
    assert!(res.is_ok());
    let Ok((album, tr_t, urls_t)) = res else {
        return;
    };

    assert!(!tr_t && !urls_t);
    assert_eq!(album.dc_m, Some(100));
    assert!(album.dl.is_some());

    // The genres of the secondary master are left out.
    assert_eq!(album.g, ["Electronic", "Rock"]);

    // Both credit parts built and pass strict namespace validator!
    assert!(album.mb_p.is_some());
    assert!(album.dc_p.is_some());
    let encoded = serde_json::to_vec(&album).unwrap_or_default();
    assert!(validate_namespace_record(NamespaceId::Albums, &encoded).is_ok());

    // Census tracks role strings & total credit counts cleanly.
    let mut c = CorpusCensus::default();
    observe_album_census(&mut c, &album, tr_t, urls_t);
    assert!(c.max_role_strings >= 2);
    assert!(c.max_credits_untruncated >= 4);

    // Telemetry comparison helpers produce valid JSON for shared-p and 2-cluster fallback.
    if let (Some(mb_p), Some(dc_p)) = (&album.mb_p, &album.dc_p) {
        let pair = encode_separate_vs_shared_p_pair(mb_p, dc_p);
        assert!(pair.is_ok());
        if let Ok((sep, shr)) = pair {
            assert!(!sep.is_empty() && !shr.is_empty());
        }
        let tc_json = encode_two_cluster_fallback(dc_p);
        assert!(tc_json.is_ok());
        if let Ok(bytes) = tc_json {
            assert!(!bytes.is_empty());
        }
    }

    // Deprecated `album_extra` and standalone `people` rejected by namespace parser.
    assert!(parse_namespace_list("album_extra").is_err());
    assert!(parse_namespace_list("people").is_err());
    assert!(parse_namespace_list("albums,people").is_ok());
}

#[test]
fn test_parse_pg_complete_i64_array_rejects_nulls_and_invalid_elements() {
    assert_eq!(
        parse_pg_complete_i64_array("{180000,245500,310000,0}"),
        Some(vec![180_000, 245_500, 310_000, 0])
    );
    assert_eq!(parse_pg_complete_i64_array("{}"), Some(Vec::new()));
    assert_eq!(parse_pg_complete_i64_array("{180000,NULL,310000}"), None);
    assert_eq!(parse_pg_complete_i64_array("{180000,null,310000}"), None);
    assert_eq!(parse_pg_complete_i64_array("{180000,,310000}"), None);
    assert_eq!(parse_pg_complete_i64_array("{180000,-5,310000}"), None);
    assert_eq!(parse_pg_complete_i64_array("{180000,abc}"), None);
    assert_eq!(parse_pg_complete_i64_array("180000,245500"), None);
    assert_eq!(parse_pg_complete_i64_array(""), None);
}

#[test]
fn test_blob_store_rejects_same_length_corrupted_existing_blob() {
    let tmp = tempfile::tempdir().ok();
    assert!(tmp.is_some());
    let Some(tmp) = tmp else { return };
    let out_dir = tmp.path().join("out");
    let store = BlobStore::new(&out_dir).ok();
    assert!(store.is_some());
    let Some(store) = store else { return };

    let payload = b"{\"hello\":\"static-metadata-atlas\"}";
    let meta = store.write_blob(payload, 3, ObjectClass::MetaBlob).ok();
    assert!(meta.is_some());
    let Some(meta) = meta else { return };

    // Writing the exact same payload again succeeds (digest matches).
    assert!(store.write_blob(payload, 3, ObjectClass::MetaBlob).is_ok());

    // Flip one byte in the existing blob while keeping identical byte length.
    let blob_path = out_dir
        .join("v1")
        .join("blobs")
        .join(format!("{}.zst", meta.blake3));
    let mut bytes = fs::read(&blob_path).unwrap_or_default();
    assert_eq!(bytes.len(), meta.wire_bytes);
    bytes[0] ^= 0xFF;
    assert!(fs::write(&blob_path, &bytes).is_ok());

    // Writing again MUST reject the corrupted same-length blob!
    let err = store.write_blob(payload, 3, ObjectClass::MetaBlob);
    assert!(err.is_err());
}

#[test]
fn test_read_exact_or_clean_eof_detects_partial_headers() {
    let mut empty = Cursor::new(Vec::<u8>::new());
    let mut hdr = [0u8; 6];
    let res_empty = read_exact_or_clean_eof(&mut empty, &mut hdr);
    assert!(matches!(res_empty, Ok(false)));

    let mut exact = Cursor::new(vec![1u8, 2, 3, 4, 5, 6]);
    let res_exact = read_exact_or_clean_eof(&mut exact, &mut hdr);
    assert!(matches!(res_exact, Ok(true)));
    assert_eq!(hdr, [1, 2, 3, 4, 5, 6]);
    let res_after = read_exact_or_clean_eof(&mut exact, &mut hdr);
    assert!(matches!(res_after, Ok(false)));

    // Truncated 3-byte partial header MUST return UnexpectedEof (never clean EOF).
    let mut partial = Cursor::new(vec![1u8, 2, 3]);
    let res_partial = read_exact_or_clean_eof(&mut partial, &mut hdr);
    assert!(matches!(
        res_partial,
        Err(ref e) if e.kind() == ErrorKind::UnexpectedEof
    ));

    // Also verify `read_bucket_frags` errors on a truncated fragment file.
    let tmp = tempfile::tempdir().ok();
    assert!(tmp.is_some());
    let Some(tmp) = tmp else { return };
    let bad_frag = tmp.path().join("b000.bin");
    assert!(fs::write(&bad_frag, [0x01u8, 0x02, 0x03]).is_ok());
    assert!(read_bucket_frags(&bad_frag, |_, _, _, _| Ok(())).is_err());
}

#[test]
fn test_acousticbrainz_two_decimal_loudness_and_deterministic_collision_merge() {
    let rec_uuid = "bbbbbbbb-cccc-dddd-eeee-ffffffffffff";
    let rec_bytes = parse_uuid_bytes(rec_uuid).unwrap_or([0u8; 16]);

    let make_row = |bpm_x10: u16,
                    key_idx: u8,
                    scale_idx: u8,
                    loud_x100: i16,
                    dyn_x100: u16,
                    dance_x100: u16,
                    onset_x100: u16| {
        let mut r = [0u8; 27];
        r[0..16].copy_from_slice(&rec_bytes);
        r[16..18].copy_from_slice(&bpm_x10.to_le_bytes());
        r[18] = (key_idx << 2) | scale_idx;
        r[19..21].copy_from_slice(&loud_x100.to_le_bytes());
        r[21..23].copy_from_slice(&dyn_x100.to_le_bytes());
        r[23..25].copy_from_slice(&dance_x100.to_le_bytes());
        r[25..27].copy_from_slice(&onset_x100.to_le_bytes());
        r
    };

    // Loudness -864 -> -8.64 (2 decimal places, not -8.6!).
    let row_a = make_row(1200, 9, 1, -864, 310, 110, 410); // 120.0 BPM, A minor, -8.64
    let row_b = make_row(1260, 0, 0, -722, 350, 120, 450); // 126.0 BPM, C major, -7.22
    let row_c = make_row(1224, 9, 1, -812, 330, 115, 430); // 122.4 BPM, A minor, -8.12

    let (_, dec_a) = decode_ab_row_27b(&row_a);
    assert_eq!(dec_a.loudness, Some(-8.64));

    let merged_1 = aggregate_ab_records(&[
        dec_a.clone(),
        decode_ab_row_27b(&row_b).1,
        decode_ab_row_27b(&row_c).1,
    ]);
    let merged_2 = aggregate_ab_records(&[
        decode_ab_row_27b(&row_c).1,
        dec_a,
        decode_ab_row_27b(&row_b).1,
    ]);
    assert_eq!(merged_1, merged_2);
    assert_eq!(merged_1.bpm, Some(122.4));
    assert_eq!(merged_1.key.as_deref(), Some("A"));
    assert_eq!(merged_1.scale.as_deref(), Some("minor"));
    assert_eq!(merged_1.loudness, Some(-8.12));
    assert_eq!(merged_1.dyn_cplx, Some(3.3));
    assert_eq!(merged_1.danceability, Some(1.15));
    assert_eq!(merged_1.onset_rate, Some(4.3));
    assert_eq!(merged_1.n_sub, Some(3));

    // Also verify end-to-end `build_acousticbrainz` aggregates collisions and updates census.
    let tmp = tempfile::tempdir().ok();
    assert!(tmp.is_some());
    let Some(tmp) = tmp else { return };
    let out_dir = tmp.path().join("out");
    let work_dir = tmp.path().join("work");
    let gen_id = "2026-12";
    let blob_store = BlobStore::new(&out_dir).ok();
    assert!(blob_store.is_some());
    let Some(blob_store) = blob_store else { return };

    let mut raw_stream = Vec::with_capacity(27 * 3);
    raw_stream.extend_from_slice(&row_a);
    raw_stream.extend_from_slice(&row_b);
    raw_stream.extend_from_slice(&row_c);
    let ab_path = tmp.path().join("ab_core_rows_27b.bin.zst");
    let ab_comp = zstd::stream::encode_all(&raw_stream[..], 3).unwrap_or_default();
    assert!(fs::write(&ab_path, &ab_comp).is_ok());

    let ab_out = build_acousticbrainz(
        &ab_path,
        None,
        None,
        &out_dir,
        &work_dir,
        gen_id,
        3,
        &blob_store,
    );
    assert!(ab_out.is_ok());
    let Ok((ab_meta, ab_stats, ab_census)) = ab_out else {
        return;
    };
    assert_eq!(ab_stats.record_count, 1);
    assert!(ab_census.max_string_bytes_untruncated >= "minor".len());

    let mut namespaces = BTreeMap::new();
    namespaces.insert(
        NamespaceId::Layer2AcousticBrainz.as_u16().to_string(),
        ab_meta,
    );
    let manifest = Manifest {
        schema_version: CLIENT_MAX_SCHEMA,
        generation_id: gen_id.to_owned(),
        unicode_version: ATLAS_UNICODE_VERSION.to_owned(),
        created_at_unix: 1_796_083_200,
        namespaces,
        blobs: BTreeMap::new(),
        changed_in_gen: None,
    };
    let m_bytes = serde_json::to_vec_pretty(&manifest).unwrap_or_default();
    assert!(
        write_atomic(
            &out_dir.join("v1").join(gen_id).join("manifest.json"),
            &m_bytes
        )
        .is_ok()
    );
    let archive = OfflineArchive::open(out_dir.to_str().unwrap_or(""), Some(gen_id), None).ok();
    assert!(archive.is_some());
    let Some(archive) = archive else { return };
    let got = archive
        .get_json::<AcousticBrainzRecord>(
            NamespaceId::Layer2AcousticBrainz,
            format!("rec:{rec_uuid}").as_bytes(),
        )
        .ok()
        .flatten();
    assert_eq!(got, Some(merged_1));
}

#[test]
fn test_census_gate_blocks_manifest_activation_while_writing_census_and_lockfile() {
    let tmp = tempfile::tempdir().ok();
    assert!(tmp.is_some());
    let Some(tmp) = tmp else { return };
    let id_dir = tmp.path().join("id_inputs");
    assert!(fs::create_dir_all(&id_dir).is_ok());

    // Build a synthetic `mbdump-cdstubs.tar.bz2` with an over-gate 35,000-byte title
    // (> MAX_STRING_BYTES_PARSE / 2 = 32,768) to trigger a real census gate failure.
    let tar_path = id_dir.join("mbdump-cdstubs.tar.bz2");
    {
        let f = fs::File::create(&tar_path).ok();
        assert!(f.is_some());
        let Some(f) = f else { return };
        let bz = BzEncoder::new(f, bzip2::Compression::fast());
        let mut tar = tar::Builder::new(bz);

        let long_title = "T".repeat(35_000);
        let release_raw =
            format!("1\t{long_title}\tSynthetic Artist\t\\N\t\\N\t5\t\\N\t\\N\t\\N\n");
        let cdtoc_raw = "1\t1\tAAAAAAAAAAAAAAAAAAAAAAAAAAA-\t10\n";

        let append_entry =
            |tar: &mut tar::Builder<BzEncoder<fs::File>>, name: &str, data: &[u8]| {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                assert!(tar.append_data(&mut header, name, data).is_ok());
            };
        append_entry(&mut tar, "mbdump/release_raw", release_raw.as_bytes());
        append_entry(&mut tar, "mbdump/cdtoc_raw", cdtoc_raw.as_bytes());
        assert!(tar.into_inner().and_then(BzEncoder::finish).is_ok());
    }
    let expected_sha = sha256_file(&tar_path).ok();
    assert!(expected_sha.is_some());

    let out_dir = tmp.path().join("out");
    let work_dir = tmp.path().join("work");
    let gen_id = "2026-12";
    let pinned_ts = 1_796_083_200i64;

    let mut cfg = CompileConfig {
        out_dir: out_dir.clone(),
        work_dir: work_dir.clone(),
        generation: gen_id.to_owned(),
        zstd_level: 1,
        psql_cmd: "psql".to_owned(),
        discogs_artists_xml: None,
        discogs_releases_xml: None,
        link_overrides: None,
        code_link_verdicts: None,
        mb_parquet_dir: None,
        id_inputs_dir: Some(id_dir),
        wikidata_tsv: None,
        muziekweb_nt: None,
        acousticbrainz_rows: None,
        link_log: None,
        namespaces: vec![NamespaceId::IdCdStubs],
        allow_census_fail: false,
        created_at_unix: Some(pinned_ts),
    };

    // Gate MUST fail and MUST NOT activate `manifest.json`, while still writing `census.json`.
    let res = run_compile(&cfg);
    assert!(matches!(res, Err(CompilerError::CensusGateFailed(_))));
    let gen_dir = out_dir.join("v1").join(gen_id);
    assert!(gen_dir.join("census.json").exists());
    assert!(!gen_dir.join("manifest.json").exists());

    let census_raw = fs::read(gen_dir.join("census.json")).unwrap_or_default();
    let report: Option<BuildCensusReport> = serde_json::from_slice(&census_raw).ok();
    assert!(report.is_some());
    if let Some(r) = report {
        assert!(!r.headroom_gate_passed);
        assert!(!r.headroom_violations.is_empty());
        assert_eq!(r.created_at_unix, pinned_ts);
        assert_eq!(
            r.input_lockfile
                .get("id_inputs_dir/mbdump-cdstubs.tar.bz2")
                .cloned(),
            expected_sha
        );
    }

    // With `allow_census_fail: true`, returns Ok diagnostically while STILL NOT activating
    // `manifest.json` on a failed census gate.
    cfg.allow_census_fail = true;
    let ok_res = run_compile(&cfg);
    assert!(ok_res.is_ok());
    assert!(!gen_dir.join("manifest.json").exists());
    if let Ok(diag_report) = ok_res {
        assert!(!diag_report.headroom_gate_passed);
        assert_eq!(diag_report.created_at_unix, pinned_ts);
    }

    // Refuse in-place overwrite when a generation already has a published `manifest.json`.
    let _ = fs::write(gen_dir.join("manifest.json"), b"{}");
    let overwrite_res = run_compile(&cfg);
    assert!(matches!(overwrite_res, Err(CompilerError::InvalidArgs(_))));
}

#[test]
fn test_url_filter_tracking_and_person_discography_census_separation() {
    let mut counts = UrlFilterCounts::default();
    assert_eq!(
        counts.record(classify_mb_rg_url_detailed(
            90,
            "https://www.discogs.com/master/123"
        )),
        Some("discogs")
    );
    assert_eq!(
        counts.record(classify_mb_rg_url_detailed(
            90,
            "http://www.discogs.com/master/123"
        )),
        None
    );
    let overlong = format!(
        "https://www.discogs.com/master/{}",
        "a".repeat(MAX_URL_BYTES_EMIT)
    );
    assert_eq!(
        classify_mb_artist_url_detailed(180, &overlong),
        UrlClassification::Overlong
    );
    assert_eq!(
        counts.record(classify_mb_artist_url_detailed(180, &overlong)),
        None
    );
    assert_eq!(counts.filtered_disallowed_urls, 1);
    assert_eq!(counts.filtered_overlong_urls, 1);

    // `person.dg.len()` must NOT conflate into `max_credits_untruncated`, while
    // strings inside `dg` are still observed.
    let person = PersonRecord {
        n: "Synthetic Composer".into(),
        dg: vec![
            json!({"id": "m:1", "t": "Long Discography Album Title String"}),
            json!({"id": "m:2", "t": "Second"}),
            json!({"id": "m:3", "t": "Third"}),
            json!({"id": "m:4", "t": "Fourth"}),
        ],
        mc: vec![json!({"id": "m:1", "t": "A", "r": "p"})],
        ..PersonRecord::default()
    };
    let mut census = CorpusCensus::default();
    let mut max_dg = 0usize;
    let mut trunc_dg = 0u64;
    observe_person_census(
        &mut census,
        &person,
        false,
        false,
        false,
        false,
        false,
        &mut max_dg,
        &mut trunc_dg,
    );
    assert_eq!(max_dg, 4);
    assert_eq!(trunc_dg, 0);
    assert_eq!(census.max_credits_untruncated, 1);
    assert!(census.max_string_bytes_untruncated >= "Long Discography Album Title String".len());
}

#[test]
fn test_discogs_xml_subtracks_anv_empty_position_studios_and_artists_nv() {
    let tmp = tempfile::tempdir().ok();
    assert!(tmp.is_some());
    let Some(tmp) = tmp else { return };

    let rel_xml = br#"<releases>
      <release id="701" status="Accepted">
        <title>Synthetic Suite</title>
        <master_id>88</master_id>
        <released>2001-05-00</released>
        <genres><genre>Electronic</genre></genres>
        <styles><style>Ambient</style></styles>
        <artists>
          <artist><id>10</id><name>Glass Harbor (2)</name><join>&amp;</join></artist>
          <artist><id>11</id><name>North Pier</name></artist>
        </artists>
        <identifiers>
          <identifier type="Barcode" value="0 12345 67890 5"/>
        </identifiers>
        <companies>
          <company>
            <id>900</id><name>Harbor Sound</name><entity_type_name>Recorded At</entity_type_name>
          </company>
          <company>
            <id>901</id><name>Pressing Plant</name><entity_type_name>Pressed By</entity_type_name>
          </company>
        </companies>
        <extraartists>
          <artist>
            <id>20</id><name>Alex Mercer (4)</name><anv>A. Mercer</anv>
            <role>Producer</role><tracks>1a, 2</tracks>
          </artist>
        </extraartists>
        <tracklist>
          <track>
            <position/>
            <title>Suite Heading</title>
            <extraartists>
              <artist><id>21</id><name>Heading Credit</name><role>Compiled By</role></artist>
            </extraartists>
            <sub_tracks>
              <track>
                <position>1a</position>
                <title>Movement I</title>
                <duration>2:30</duration>
                <artists><artist><id>999</id><name>Ignored Track Artist</name></artist></artists>
                <extraartists>
                  <artist>
                    <id>22</id><name>Sub Player</name><anv>S. Player</anv><role>Oboe</role>
                  </artist>
                </extraartists>
              </track>
            </sub_tracks>
            <duration>5:00</duration>
          </track>
          <track>
            <position>2</position>
            <title>Coda</title>
            <duration>1:02:03</duration>
          </track>
        </tracklist>
      </release>
    </releases>"#;

    let rel_path = tmp.path().join("releases.xml.gz");
    write_gz(&rel_path, rel_xml);

    let mut parsed_rels = Vec::new();
    let cnt = stream_discogs_releases_xml(&rel_path, |r| {
        parsed_rels.push(r);
        Ok(())
    });
    assert!(cnt.is_ok());
    assert_eq!(parsed_rels.len(), 1);
    let rel = &parsed_rels[0];
    assert_eq!(rel.release_id, 701);
    assert_eq!(rel.master_id, Some(88));
    assert_eq!(rel.year, Some(2001));
    assert_eq!(rel.formatted_artist_name(), "Glass Harbor & North Pier");
    assert_eq!(rel.barcodes, vec!["0 12345 67890 5"]);
    assert_eq!(rel.studios.len(), 1);
    assert_eq!(rel.studios[0].kind, "recorded_at");
    assert_eq!(rel.studios[0].name, "Harbor Sound");

    // Pre-order tracks: seq 1 heading (pos=""), seq 2 subtrack ("1a"), seq 3 ("2").
    assert_eq!(rel.tracks.len(), 3);
    assert_eq!(rel.track_count(), 2);
    assert_eq!(rel.tracks[0].seq, 1);
    assert_eq!(rel.tracks[0].position, "");
    assert_eq!(rel.tracks[0].duration_ms, Some(300_000));
    assert_eq!(rel.tracks[1].seq, 2);
    assert_eq!(rel.tracks[1].position, "1a");
    assert_eq!(rel.tracks[1].duration_ms, Some(150_000));
    assert_eq!(rel.tracks[2].seq, 3);
    assert_eq!(rel.tracks[2].position, "2");
    assert_eq!(rel.tracks[2].duration_ms, Some(3_723_000));

    // Credits preserve order, `<anv>` -> `credited_as`, and empty-position -> `#1`.
    assert_eq!(rel.credits.len(), 3);
    assert_eq!(rel.credits[0].track_pos, "1a, 2");
    assert_eq!(rel.credits[0].credited_as, "A. Mercer");
    assert_eq!(rel.credits[1].track_pos, "#1");
    assert_eq!(rel.credits[1].artist_id, Some(21));
    assert_eq!(rel.credits[2].track_pos, "1a");
    assert_eq!(rel.credits[2].credited_as, "S. Player");
    assert_eq!(rel.credits[2].role, "Oboe");
    assert!(rel.has_classed_credit());

    assert_eq!(parse_discogs_duration_ms("4:45"), Some(285_000));
    assert_eq!(parse_discogs_duration_ms("0:00"), None);
    assert_eq!(parse_discogs_year_str("1999-03-00"), Some(1999));

    // Artists XML extracts `members`, `groups`, `aliases`, AND `<namevariations>`.
    let art_xml = br#"<artists>
      <artist>
        <id>42</id>
        <name>Glass Harbor</name>
        <namevariations>
          <name>G. Harbor</name><name>Glass &amp; Harbor</name><name/>
        </namevariations>
        <members><id>100</id><name id="100">Member One</name></members>
        <groups><name id="200">Parent Group</name></groups>
        <aliases><name id="300"/></aliases>
      </artist>
    </artists>"#;
    let art_path = tmp.path().join("artists.xml.gz");
    write_gz(&art_path, art_xml);
    let mut parsed_arts = Vec::new();
    let acnt = stream_discogs_artists_xml(&art_path, |a| {
        parsed_arts.push(a);
        Ok(())
    });
    assert!(acnt.is_ok());
    assert_eq!(parsed_arts.len(), 1);
    assert_eq!(parsed_arts[0].id, 42);
    assert_eq!(parsed_arts[0].members, vec![100]);
    assert_eq!(parsed_arts[0].groups, vec![200]);
    assert_eq!(parsed_arts[0].aliases, vec![300]);
    assert_eq!(
        parsed_arts[0].name_variations,
        vec!["G. Harbor", "Glass & Harbor"]
    );
}

#[test]
fn test_derived_links_global_1to1_gates_version_parity_tc1_and_overrides() {
    let mk = |key: &str, artist: &str, title: &str, tracks: &[&str], durs: &[Option<u32>]| {
        DerivedCandidate {
            album_key: key.to_owned(),
            artist: artist.to_owned(),
            title: title.to_owned(),
            track_titles: tracks.iter().map(|s| (*s).to_owned()).collect(),
            track_durs_ms: durs.to_vec(),
        }
    };

    let mb_items = vec![
        // 1. Clean 5-track match (4/5 = 80% track titles, <= 3000ms diff, "Alive" != "live").
        mk(
            "m:00000000-0000-0000-0000-000000000001",
            "North Pier",
            "Stay Alive",
            &["One", "Two", "Three", "Four", "Five (Alt)"],
            &[
                Some(200_000),
                Some(210_000),
                Some(220_000),
                Some(230_000),
                Some(240_000),
            ],
        ),
        // 2. Version-word parity failure ("Live" vs studio).
        mk(
            "m:00000000-0000-0000-0000-000000000002",
            "North Pier",
            "Harbor Live",
            &["A", "B"],
            &[Some(100_000), Some(110_000)],
        ),
        // 3. Track title < 80% (3/5 = 60% rejected).
        mk(
            "m:00000000-0000-0000-0000-000000000003",
            "North Pier",
            "Low Title Match",
            &["T1", "T2", "T3", "X4", "X5"],
            &[None, None, None, None, None],
        ),
        // 4. Duration conflict (> 3000 ms).
        mk(
            "m:00000000-0000-0000-0000-000000000004",
            "North Pier",
            "Dur Conflict",
            &["A", "B"],
            &[Some(200_000), Some(200_000)],
        ),
        // 5. tc == 1 WITHOUT durations -> rejected!
        mk(
            "m:00000000-0000-0000-0000-000000000005",
            "North Pier",
            "Single No Dur",
            &["Solo"],
            &[None],
        ),
        // 6. tc == 1 WITH paired durations <= 3000ms -> accepted!
        mk(
            "m:00000000-0000-0000-0000-000000000006",
            "North Pier",
            "Single With Dur",
            &["Solo"],
            &[Some(240_000)],
        ),
        // 7. Denied by override.
        mk(
            "m:00000000-0000-0000-0000-000000000007",
            "North Pier",
            "Denied LP",
            &["A", "B"],
            &[Some(180_000), Some(190_000)],
        ),
        // 8. Global 1:1 non-uniqueness: SAME m:000...008 appears under TWO distinct keys!
        mk(
            "m:00000000-0000-0000-0000-000000000008",
            "North Pier",
            "Alias Key One",
            &["A", "B"],
            &[Some(100_000), Some(100_000)],
        ),
        mk(
            "m:00000000-0000-0000-0000-000000000008",
            "North Pier",
            "Alias Key Two",
            &["A", "B"],
            &[Some(100_000), Some(100_000)],
        ),
        // 9. Existing non-auto-matching MB album linked only via `force` override.
        mk(
            "m:00000000-0000-0000-0000-000000000099",
            "North Pier",
            "Forced MB Title",
            &["F1"],
            &[Some(120_000)],
        ),
    ];

    let dc_items = vec![
        mk(
            "dm:101",
            "North Pier",
            "Stay Alive",
            &["One", "Two", "Three", "Four", "Different"],
            &[Some(202_500), None, Some(220_000), None, Some(240_000)],
        ),
        mk(
            "dm:102",
            "North Pier",
            "Harbor Live (Acoustic)",
            &["A", "B"],
            &[Some(100_000), Some(110_000)],
        ),
        mk(
            "dm:103",
            "North Pier",
            "Low Title Match",
            &["T1", "T2", "T3", "Y4", "Y5"],
            &[None, None, None, None, None],
        ),
        mk(
            "dm:104",
            "North Pier",
            "Dur Conflict",
            &["A", "B"],
            &[Some(200_000), Some(204_500)],
        ),
        mk("dr:105", "North Pier", "Single No Dur", &["Solo"], &[None]),
        mk(
            "dr:106",
            "North Pier",
            "Single With Dur",
            &["Solo"],
            &[Some(242_000)],
        ),
        mk(
            "dm:107",
            "North Pier",
            "Denied LP",
            &["A", "B"],
            &[Some(180_000), Some(190_000)],
        ),
        mk(
            "dm:108",
            "North Pier",
            "Alias Key One",
            &["A", "B"],
            &[Some(100_000), Some(100_000)],
        ),
        mk(
            "dm:109",
            "North Pier",
            "Alias Key Two",
            &["A", "B"],
            &[Some(100_000), Some(100_000)],
        ),
        mk(
            "dm:999",
            "North Pier",
            "Forced Discogs Title",
            &["F1"],
            &[Some(120_000)],
        ),
    ];

    // Notice item 2 keys differ because title has "(Acoustic)"; test version parity via
    // matching exact key with differing non-alnum or test evaluate_derived_pair directly too.
    let overrides = LinkOverrides::from_json_str(
        r#"{
            "deny": [["m:00000000-0000-0000-0000-000000000007", "dm:107"]],
            "force": [["m:00000000-0000-0000-0000-000000000099", "dm:999"]]
        }"#,
    );
    assert!(overrides.is_ok());
    let Ok(overrides) = overrides else { return };

    let res_ok = match_derived_link_candidates(&mb_items, &dc_items, &overrides);
    assert!(res_ok.is_ok(), "derived link matching failed: {res_ok:?}");
    let Ok(res) = res_ok else { return };
    // Accepted: #1 (dm:101), #6 (dr:106), plus forced #99 (dm:999).
    assert_eq!(res.summary.accepted_auto_dm, 1);
    assert_eq!(res.summary.accepted_auto_dr, 1);
    assert_eq!(res.summary.accepted_override_force, 1);
    assert_eq!(res.summary.total_accepted, 3);
    assert_eq!(res.summary.rejected_track_titles, 1);
    assert_eq!(res.summary.rejected_duration_conflict, 1);
    assert_eq!(res.summary.rejected_single_track_no_duration, 1);
    assert_eq!(res.summary.rejected_override_deny, 1);
    // Global 1:1 MUST reject BOTH edges for m:000...008 across keys!
    assert_eq!(res.summary.rejected_global_non_unique, 2);
    assert!(
        !res.mb_to_link
            .contains_key("m:00000000-0000-0000-0000-000000000008")
    );
    assert_eq!(
        res.mb_to_link
            .get("m:00000000-0000-0000-0000-000000000001")
            .map(|d| (d.tier.as_str(), d.dc_id.as_str())),
        Some((TIER_EXACT_TITLE_TRACKS, "dm:101"))
    );
    assert_eq!(
        res.mb_to_link
            .get("m:00000000-0000-0000-0000-000000000099")
            .map(|d| (d.tier.as_str(), d.dc_id.as_str())),
        Some((TIER_OVERRIDE_FORCE, "dm:999"))
    );

    // Direct version-word parity check on identical key (e.g. "Harbor" vs "Harbor Live").
    let v_res = atlas_compiler::builders::derived_links::evaluate_derived_pair(
        &mb_items[1],
        &dc_items[1],
        &LinkOverrides::default(),
    );
    assert_eq!(
        v_res,
        atlas_compiler::builders::derived_links::PairGateVerdict::RejectVersionWord
    );
}

/// `releases.xml.gz` of one month: release, master or 0, artist ID and role.
fn write_releases_xml(path: &Path, releases: &[(u32, u32, u32, &str)]) {
    let releases = releases.iter().map(|(id, master, artist, role)| {
        let master = match master {
            0 => String::new(),
            _ => format!("<master_id>{master}</master_id>"),
        };
        format!(
            "<release id=\"{id}\"><title>Tide</title>{master}<extraartists><artist>\
             <id>{artist}</id>\
             <name>Artist {artist}</name><role>{role}</role></artist></extraartists><tracklist>\
             <track><position>1</position><title>Sea</title></track></tracklist></release>"
        )
    });
    let xml = format!("<releases>{}</releases>", releases.collect::<String>());
    write_gz(path, xml.as_bytes());
}

/// Whose page an album is on follows the compiler: for each kind of album, a release changes
/// from November to December, and the people who gain or lose the album are counted.
#[test]
fn test_bench_churn_counts_pages_as_the_compiler_makes_them() {
    let bass = |id, master, artist| (id, master, artist, "Bass");
    type Month<'a> = &'a [(u32, u32, u32, &'a str)];
    let cases: &[(&str, &str, Month, Month, [u64; 2])] = &[
        (
            "a master that MusicBrainz has, with one release: its word is enough",
            "m:a\tm\t50\nm:a\te\t50\n",
            &[bass(501, 50, 1)],
            &[bass(501, 50, 2)],
            [1, 2],
        ),
        (
            "the same with two releases: they have to agree",
            "m:a\tm\t50\n",
            &[bass(501, 50, 1), bass(502, 50, 1)],
            &[bass(501, 50, 1), bass(502, 50, 2)],
            [1, 1],
        ),
        (
            "a master that only Discogs has needs two",
            "",
            &[bass(501, 50, 1)],
            &[bass(501, 50, 2)],
            [0, 0],
        ),
        (
            "an album that is one edition of a master is not that master",
            "m:a\tr\t502\n",
            &[bass(501, 50, 1), bass(502, 50, 3)],
            &[bass(501, 50, 1), bass(502, 50, 4)],
            [1, 2],
        ),
        (
            "an album of two releases without a master: they have to agree",
            "m:a\tr\t601\nm:a\tr\t602\n",
            &[bass(601, 0, 1), bass(602, 0, 2)],
            &[bass(601, 0, 1), bass(602, 0, 3)],
            [0, 0],
        ),
        (
            "a release on two albums is on both",
            "m:a\tr\t601\nm:b\tr\t601\n",
            &[bass(601, 0, 1)],
            &[bass(601, 0, 2)],
            [1, 2],
        ),
        (
            "a release that left the album's master is still one release of the album",
            "m:a\tm\t50\nm:a\tr\t502\n",
            &[bass(501, 50, 1), bass(502, 50, 1)],
            &[bass(501, 50, 1), bass(502, 0, 1)],
            [1, 0],
        ),
        (
            "a set only lends credits, so the album is not that record",
            "m:a\ts\t601\n",
            &[bass(601, 0, 1)],
            &[bass(601, 0, 2)],
            [0, 0],
        ),
    ];
    for (what, links, old, new, [on_pages, changed]) in cases {
        let rep = bench_churn(links, old, new);
        let people = rep.people_dc_studio_only;
        assert_eq!(people.old_distinct_people, *on_pages, "{what}");
        assert_eq!(people.changed_people_records, *changed, "{what}");
    }
}

#[test]
fn test_bench_churn_counts_each_kind_of_album_and_mastering_apart() {
    let old = [
        (1001, 10, 50, "Producer"),
        (1002, 10, 50, "Producer"),
        (1003, 10, 60, "Mastered By"),
        (1004, 10, 60, "Mastered By"),
        (2001, 0, 70, "Bass"),
        (2002, 20, 70, "Bass"),
    ];
    // Another mastering engineer, and a new release.
    let mut new = old.to_vec();
    new[2].2 = 61;
    new[3].2 = 61;
    new.push((2003, 0, 71, "Guitar"));
    // It only opens an album, so it has no record that could be added.
    new.push((2004, 0, 72, "Guitar"));
    let rep = bench_churn("m:a\tm\t10\nm:b\ta\t2004\n", &old, &new);

    assert_eq!(
        (rep.old_xml.as_str(), rep.new_xml.as_str()),
        ("old.xml.gz", "new.xml.gz")
    );
    assert_eq!(rep.linked_albums, 1);
    assert_eq!(rep.musicbrainz_albums.modified, 1);
    assert_eq!(rep.masters.unchanged, 1);
    assert_eq!((rep.standalones.unchanged, rep.standalones.added), (1, 1));
    assert_eq!(rep.combined_albums.total_union, 4);
    assert_eq!(rep.people_dc_studio_only.changed_people_records, 0);
    assert_eq!(
        rep.people_dc_with_mastering_and_artwork
            .changed_people_records,
        2
    );
    assert_eq!(rep.people_dc_extra_changed_records_from_m_a, 2);
}

#[allow(clippy::unwrap_used)]
fn bench_churn(
    links: &str,
    old: &[(u32, u32, u32, &str)],
    new: &[(u32, u32, u32, &str)],
) -> BenchChurnReport {
    let tmp = tempfile::tempdir().unwrap();
    let at = |name: &str| tmp.path().join(name);
    write_releases_xml(&at("old.xml.gz"), old);
    write_releases_xml(&at("new.xml.gz"), new);
    fs::write(at("links.tsv"), links).unwrap();
    let artist = "50505050-5050-5050-5050-505050505050";
    fs::write(
        at("crosswalk.tsv"),
        format!("discogs_artist_id\tmb_artist_gid\n50\t{artist}\n"),
    )
    .unwrap();
    let cfg = BenchChurnConfig {
        old_xml: at("old.xml.gz"),
        new_xml: at("new.xml.gz"),
        crosswalk: Some(at("crosswalk.tsv")),
        wikidata: None,
        link_log: at("links.tsv"),
        out: at("churn.json"),
        work_dir: at("work"),
        psql_cmd: "psql".into(),
        use_pg: false,
        n_buckets: 4,
        zstd_level: 3,
    };
    let report = run_bench_churn(&cfg).unwrap();
    assert!(at("churn.json").exists());
    report
}

#[test]
fn test_people_requires_albums_and_unified_albums_people_compilation() {
    let tmp = tempfile::tempdir().ok();
    assert!(tmp.is_some());
    let Some(tmp) = tmp else { return };

    // 1. `--namespaces people` without `albums` fails cleanly in both CLI parser & `run_compile`.
    let parsed_err = parse_namespace_list("people");
    assert!(matches!(parsed_err, Err(CompilerError::InvalidArgs(_))));
    let parsed_err2 = parse_namespace_list("people,redirects");
    assert!(matches!(parsed_err2, Err(CompilerError::InvalidArgs(_))));

    let bad_cfg = CompileConfig {
        out_dir: tmp.path().join("bad_out"),
        work_dir: tmp.path().join("bad_work"),
        generation: "2026-12".into(),
        zstd_level: 1,
        psql_cmd: "psql".into(),
        discogs_artists_xml: None,
        discogs_releases_xml: None,
        link_overrides: None,
        code_link_verdicts: None,
        mb_parquet_dir: None,
        id_inputs_dir: None,
        wikidata_tsv: None,
        muziekweb_nt: None,
        acousticbrainz_rows: None,
        link_log: None,
        namespaces: vec![NamespaceId::People],
        allow_census_fail: false,
        created_at_unix: Some(1_796_083_200),
    };
    assert!(matches!(
        run_compile(&bad_cfg),
        Err(CompilerError::InvalidArgs(_))
    ));

    // 2. End-to-end `albums` + `people` compilation through the unified fragment path.
    let rg_uuid = "10000000-0000-0000-0000-000000000001";
    // Two more MusicBrainz albums, with no release of their own: one shares the master, and
    // one has its entry by a derived link.
    let shares_uuid = "10000000-0000-0000-0000-000000000002";
    let derived_uuid = "10000000-0000-0000-0000-000000000003";
    let rel_uuid = "20000000-0000-0000-0000-000000000001";
    let rec_uuid = "30000000-0000-0000-0000-000000000001";
    let tr_uuid = "40000000-0000-0000-0000-000000000001";
    let artist_uuid = "50000000-0000-0000-0000-000000000001";
    let prod_uuid = "60000000-0000-0000-0000-000000000001";

    let mock_psql = write_mock_psql(
        tmp.path(),
        &[
            ("FROM mb.link_type", "141\tproducer\n"),
            ("FROM mb.release_group_primary_type", "1\tAlbum\n"),
            ("FROM mb.release_group_secondary_type", ""),
            ("FROM mb.area", "1\tNetherlands\n"),
            (
                "FROM crosswalk.release_group_mb_discogs",
                &format!("1\t{rg_uuid}\t77\tt\t1\tt\n2\t{shares_uuid}\t77\tt\t1\tt\n"),
            ),
            ("ORDER BY x.by_url DESC", ""),
            ("FROM crosswalk.artist_mb_discogs", ""),
            (
                "SELECT id, gid::text FROM mb.release_group",
                &format!("1\t{rg_uuid}\n2\t{shares_uuid}\n3\t{derived_uuid}\n"),
            ),
            (
                "SELECT id, gid::text FROM mb.artist",
                &format!("10\t{artist_uuid}\n11\t{prod_uuid}\n12\t{MB_THEATRE}\n"),
            ),
            ("SELECT id, release_group FROM mb.release", "100\t1\n"),
            (
                "FROM mb.artist_credit_name acn JOIN mb.artist",
                &format!("7\t{artist_uuid}\n"),
            ),
            (
                "FROM mb.release_group rg LEFT JOIN rep",
                &format!(
                    "1\t{rg_uuid}\tUnified LP\t1\t7\t2020\t100\t{rel_uuid}\n\
                     2\t{shares_uuid}\tUnified LP Two\t1\t7\t2020\t\\N\t\\N\n\
                     3\t{derived_uuid}\tDerived LP\t1\t7\t2020\t\\N\t\\N\n"
                ),
            ),
            (
                "SELECT id, gid::text, release_group, COALESCE(artist_credit, 0) FROM mb.release",
                &format!("100\t{rel_uuid}\t1\t7\n"),
            ),
            (
                "FROM mb.release_group rg JOIN mb.artist_credit_name",
                &format!("{rg_uuid}\t0\t{artist_uuid}\tMain Act\n"),
            ),
            (
                "FROM mb.track t JOIN mb.medium m",
                &format!("100\t1\t1\tOpening\t180000\t200\t{rec_uuid}\t{tr_uuid}\n"),
            ),
            (
                "FROM mb.l_artist_release lar",
                &format!(
                    "100\t500\t141\t{prod_uuid}\tMb Producer\t\n\
                     100\t501\t141\t{MB_THEATRE}\t[theatre]\t\n"
                ),
            ),
            (
                "FROM discogs.master m",
                "77\t701\tUnified LP\t2020\t{Electronic}\t{Ambient}\t{80}\t{Main Act}\n\
                 78\t704\tMaster only on Discogs\t2021\t{}\t{}\t{80}\t{Main Act}\n",
            ),
            (
                "FROM mb.artist",
                &format!(
                    "10\t{artist_uuid}\tMain Act\tMain Act\t1\t1\t0\t0\t0\t0\t0\t0\tf\n\
                     11\t{prod_uuid}\tMb Producer\tProducer, Mb\t1\t1\t0\t0\t0\t0\t0\t0\tf\n\
                     12\t{MB_THEATRE}\t[theatre]\t[theatre]\t1\t1\t0\t0\t0\t0\t0\t0\tf\n"
                ),
            ),
            ("FROM discogs.artist", "90\tDiscogs Engineer (2)\n"),
        ],
    );

    let dc_xml_path = tmp.path().join("releases.xml.gz");
    write_gz(
        &dc_xml_path,
        br#"<releases>
          <release id="701">
            <title>Unified LP</title>
            <master_id>77</master_id>
            <released>2020</released>
            <extraartists>
              <artist><id>90</id><name>Discogs Engineer (2)</name><role>Recorded By</role></artist>
            </extraartists>
            <tracklist><track><position>1</position><title>Opening</title></track></tracklist>
          </release>
          <release id="702">
            <title>Unified LP</title>
            <master_id>77</master_id>
            <released>2020</released>
            <tracklist><track><position>1</position><title>Opening</title></track></tracklist>
          </release>
          <release id="703">
            <title>Only on Discogs</title>
            <released>2021</released>
            <extraartists>
              <artist><id>90</id><name>Discogs Engineer (2)</name><role>Recorded By</role></artist>
            </extraartists>
            <tracklist><track><position>1</position><title>Closing</title></track></tracklist>
          </release>
          <release id="704">
            <title>Master only on Discogs</title>
            <master_id>78</master_id>
            <released>2021</released>
            <extraartists>
              <artist><id>90</id><name>Discogs Engineer (2)</name><role>Recorded By</role></artist>
            </extraartists>
            <tracklist><track><position>1</position><title>Middle</title></track></tracklist>
          </release>
          <release id="705">
            <title>Derived LP</title>
            <released>2020</released>
            <extraartists>
              <artist><id>90</id><name>Discogs Engineer (2)</name><role>Recorded By</role></artist>
            </extraartists>
            <tracklist><track><position>1</position><title>Derived</title></track></tracklist>
          </release>
        </releases>"#,
    );

    let pg = PgClient::new(mock_psql.to_string_lossy().as_ref());
    let lookups = SharedLookups::load(
        &pg,
        LookupNeeds::for_namespaces(&[NamespaceId::Albums, NamespaceId::People]),
        None,
        &CodeLinkVerdicts::default(),
    );
    assert!(lookups.is_ok(), "lookups failed: {lookups:?}");
    let Ok(lookups) = lookups else { return };

    let out_dir = tmp.path().join("out");
    let work_dir = tmp.path().join("work");
    let gen_id = "2026-12";
    let blob_store = BlobStore::new(&out_dir).ok();
    assert!(blob_store.is_some());
    let Some(blob_store) = blob_store else { return };

    let derived_key = format!("m:{derived_uuid}");
    let mut derived = DerivedLinksMap::default();
    derived.dc_rel_to_mb_key.insert(705, derived_key.clone());
    derived.mb_to_link.insert(
        derived_key.clone(),
        DerivedLink {
            tier: TIER_EXACT_TITLE_TRACKS.to_owned(),
            dc_id: "dr:705".to_owned(),
        },
    );

    let albums_out = build_albums_with_shards(
        &pg,
        &lookups,
        &derived,
        None,
        Some(&dc_xml_path),
        LinkLog::default(),
        true,
        &out_dir,
        &work_dir,
        gen_id,
        1,
        &blob_store,
        16,
        16,
    );
    assert!(albums_out.is_ok(), "albums failed: {albums_out:?}");
    let Ok(albums_out) = albums_out else { return };
    let studio_entries = albums_out
        .credits_telemetry
        .people_dc_rule
        .entries_studio_only;
    assert!(albums_out.people_frags_dir.is_some());
    let Some(frags_dir) = albums_out.people_frags_dir else {
        return;
    };

    let people_out = build_people_with_shards(
        &pg,
        &lookups,
        None,
        None,
        frags_dir,
        albums_out.credited_dc_artists,
        &out_dir,
        &work_dir,
        gen_id,
        1,
        &blob_store,
        16,
    );
    assert!(people_out.is_ok(), "people failed: {people_out:?}");
    let Ok(people_out) = people_out else { return };

    let mut namespaces = BTreeMap::new();
    namespaces.insert(
        NamespaceId::Albums.as_u16().to_string(),
        albums_out.albums.0,
    );
    namespaces.insert(NamespaceId::People.as_u16().to_string(), people_out.meta);
    let manifest = Manifest {
        schema_version: CLIENT_MAX_SCHEMA,
        generation_id: gen_id.to_owned(),
        unicode_version: ATLAS_UNICODE_VERSION.to_owned(),
        created_at_unix: 1_796_083_200,
        namespaces,
        blobs: BTreeMap::new(),
        changed_in_gen: None,
    };
    let m_bytes = serde_json::to_vec_pretty(&manifest).unwrap_or_default();
    assert!(
        write_atomic(
            &out_dir.join("v1").join(gen_id).join("manifest.json"),
            &m_bytes
        )
        .is_ok()
    );

    let archive = OfflineArchive::open(out_dir.to_str().unwrap_or(""), Some(gen_id), None);
    assert!(archive.is_ok());
    let Ok(archive) = archive else { return };

    // MB producer card receives unified role-class `mc` (`"r": "p"`, never legacy `"lt"`).
    let prod = archive
        .get_json::<PersonRecord>(NamespaceId::People, format!("a:{prod_uuid}").as_bytes())
        .ok()
        .flatten();
    assert!(prod.is_some());
    if let Some(p) = prod {
        assert_eq!(p.mc.len(), 1);
        assert_eq!(p.mc[0]["id"], format!("m:{rg_uuid}"));
        assert_eq!(p.mc[0]["r"], "p");
        assert!(p.mc[0].get("lt").is_none());
    }

    // The album credits a placeholder artist too, whose record does not list it.
    let album =
        archive.get_json::<AlbumRecord>(NamespaceId::Albums, format!("m:{rg_uuid}").as_bytes());
    let credited = album.ok().flatten().and_then(|a| a.mb_p);
    assert!(credited.is_some_and(|part| part.p.iter().any(|p| p.0 == MB_THEATRE)));
    let theatre = archive
        .get_json::<PersonRecord>(NamespaceId::People, format!("a:{MB_THEATRE}").as_bytes())
        .ok()
        .flatten();
    assert!(theatre.is_some_and(|p| p.special_purpose && p.mc.is_empty()));

    // One credited edition puts the engineer on the page for all three MusicBrainz albums,
    // and not for the two records that only Discogs has.
    for key in ["dr:703", "dm:78"] {
        let record = archive.get_json::<AlbumRecord>(NamespaceId::Albums, key.as_bytes());
        assert!(
            record.is_ok_and(|r| r.is_some_and(|r| r.dc_p.is_some())),
            "{key}"
        );
    }
    assert_eq!(studio_entries, 3);
    let eng = archive
        .get_json::<PersonRecord>(NamespaceId::People, b"da:90")
        .ok()
        .flatten();
    assert!(eng.is_some());
    if let Some(e) = eng {
        assert_eq!(e.n, "Discogs Engineer");
        let on: BTreeSet<_> = e.dc.iter().filter_map(|c| c["id"].as_str()).collect();
        let (own, shares) = (format!("m:{rg_uuid}"), format!("m:{shares_uuid}"));
        assert_eq!(on, BTreeSet::from([&*own, &*shares, &*derived_key]));
        assert!(e.dc.iter().all(|c| c["r"] == "r"));
    }
}

#[test]
fn test_standalone_eligibility_referential_integrity_across_albums_title_barcode_and_derived() {
    let tmp = tempfile::tempdir().ok();
    assert!(tmp.is_some());
    let Some(tmp) = tmp else { return };

    // Release 1001: 2 tracks, ONLY unclassed credit ("Copyright") -> EXCLUDED everywhere.
    // Release 1002: 2 tracks, classed credit ("Producer") -> INCLUDED in albums, title, barcode,
    //               and eligible for derived links.
    let mock_psql = write_mock_psql(
        tmp.path(),
        &[
            (
                "FROM discogs.release r JOIN discogs.release_credit c",
                "1001\tCopyright\n1002\tProducer\n",
            ),
            (
                "COALESCE(r.year, 0) FROM discogs.release r WHERE r.master_id IS NULL",
                "1001\t{Solo Act}\tUnclassed EP\t2\t2021\n\
                 1002\t{Solo Act}\tClassed EP\t2\t2021\n",
            ),
            (
                "COALESCE(r.track_count, 0) FROM discogs.release r",
                "1001\t0\tUnclassed EP\t{10}\t{Solo Act}\t2021\t2\n\
                 1002\t0\tClassed EP\t{10}\t{Solo Act}\t2021\t2\n",
            ),
            (
                "FROM discogs.release_identifier i",
                "111111111111\t1001\t\\N\tUnclassed EP\t2\n\
                 222222222222\t1002\t\\N\tClassed EP\t2\n",
            ),
            (
                "FROM discogs.release r",
                "1001\t0\tUnclassed EP\t2021\t{Rock}\t{}\t{10}\t{Solo Act}\t2\tt\n\
                 1002\t0\tClassed EP\t2021\t{Rock}\t{}\t{10}\t{Solo Act}\t2\tt\n",
            ),
            (
                "FROM discogs.release_track",
                "1001\t1\t1\tU1\t180\n1001\t2\t2\tU2\t180\n\
                 1002\t1\t1\tC1\t180\n1002\t2\t2\tC2\t180\n",
            ),
            (
                "FROM discogs.release_credit",
                "1001\t\t20\tCopy Corp\tCopyright\n\
                 1002\t\t21\tJane Prod\tProducer\n",
            ),
            (
                "SELECT id FROM discogs.release WHERE master_id IS NULL",
                "1001\n1002\n",
            ),
        ],
    );

    let dc_xml_path = tmp.path().join("standalones.xml.gz");
    write_gz(
        &dc_xml_path,
        br#"<releases>
          <release id="1001">
            <title>Unclassed EP</title>
            <released>2021</released>
            <artists><artist><id>10</id><name>Solo Act</name></artist></artists>
            <extraartists>
              <artist><id>20</id><name>Copy Corp</name><role>Copyright</role></artist>
            </extraartists>
            <tracklist>
              <track><position>1</position><title>U1</title></track>
              <track><position>2</position><title>U2</title></track>
            </tracklist>
          </release>
          <release id="1002">
            <title>Classed EP</title>
            <released>2021</released>
            <artists><artist><id>10</id><name>Solo Act</name></artist></artists>
            <extraartists>
              <artist><id>21</id><name>Jane Prod</name><role>Producer</role></artist>
            </extraartists>
            <tracklist>
              <track><position>1</position><title>C1</title></track>
              <track><position>2</position><title>C2</title></track>
            </tracklist>
          </release>
        </releases>"#,
    );

    let pg = PgClient::new(mock_psql.to_string_lossy().as_ref());
    let lookups = SharedLookups::load(
        &pg,
        LookupNeeds::for_namespaces(&[
            NamespaceId::Albums,
            NamespaceId::IdTitle,
            NamespaceId::IdBarcode,
        ]),
        None,
        &CodeLinkVerdicts::default(),
    );
    assert!(lookups.is_ok(), "lookups failed: {lookups:?}");
    let Ok(lookups) = lookups else { return };
    assert!(!lookups.is_eligible_standalone(1001, 2));
    assert!(lookups.is_eligible_standalone(1002, 2));

    // Derived links candidate collection excludes 1001 and counts only 1002.
    let dl = compute_derived_links(
        &pg,
        &lookups,
        &LinkOverrides::default(),
        "",
        &tmp.path().join("dl_work"),
    );
    assert!(dl.is_ok(), "derived_links failed: {dl:?}");
    if let Ok(ref dl_map) = dl {
        assert_eq!(dl_map.summary.unlinked_dc_standalone_candidates, 1);
    }

    // Check BOTH XML-backed albums + independent PG-mode title/barcode (None) and coupled (Some).
    for (label, xml_opt, pass_set) in [
        ("xml_coupled", Some(dc_xml_path.as_path()), true),
        ("pg_independent", None, false),
    ] {
        let out_dir = tmp.path().join(format!("out_{label}"));
        let work_dir = tmp.path().join(format!("work_{label}"));
        let gen_id = "2026-12";
        let blob_store = BlobStore::new(&out_dir).ok();
        assert!(blob_store.is_some());
        let Some(blob_store) = blob_store else { return };

        let albums_out = build_albums_with_shards(
            &pg,
            &lookups,
            &DerivedLinksMap::default(),
            None,
            xml_opt,
            LinkLog::default(),
            false,
            &out_dir,
            &work_dir,
            gen_id,
            1,
            &blob_store,
            16,
            16,
        );
        assert!(albums_out.is_ok(), "{label} albums failed: {albums_out:?}");
        let Ok(albums_out) = albums_out else { return };
        assert!(!albums_out.emitted_standalone_rids.contains(&1001));
        assert!(albums_out.emitted_standalone_rids.contains(&1002));

        let set_ref = pass_set.then_some(&albums_out.emitted_standalone_rids);
        let title_out = build_title_with_shards(
            &pg,
            &lookups,
            &DerivedLinksMap::default(),
            set_ref,
            &out_dir,
            &work_dir,
            gen_id,
            1,
            &blob_store,
            16,
        );
        assert!(title_out.is_ok(), "{label} title failed: {title_out:?}");
        let Ok((title_meta, _, _)) = title_out else {
            return;
        };

        let bc_out = build_barcode_with_shards(
            &pg,
            &lookups,
            &DerivedLinksMap::default(),
            set_ref,
            &out_dir,
            &work_dir,
            gen_id,
            1,
            &blob_store,
            16,
        );
        assert!(bc_out.is_ok(), "{label} barcode failed: {bc_out:?}");
        let Ok((bc_meta, _, _)) = bc_out else { return };

        let mut namespaces = BTreeMap::new();
        namespaces.insert(
            NamespaceId::Albums.as_u16().to_string(),
            albums_out.albums.0,
        );
        namespaces.insert(NamespaceId::IdTitle.as_u16().to_string(), title_meta);
        namespaces.insert(NamespaceId::IdBarcode.as_u16().to_string(), bc_meta);
        let manifest = Manifest {
            schema_version: CLIENT_MAX_SCHEMA,
            generation_id: gen_id.to_owned(),
            unicode_version: ATLAS_UNICODE_VERSION.to_owned(),
            created_at_unix: 1_796_083_200,
            namespaces,
            blobs: BTreeMap::new(),
            changed_in_gen: None,
        };
        let m_bytes = serde_json::to_vec_pretty(&manifest).unwrap_or_default();
        assert!(
            write_atomic(
                &out_dir.join("v1").join(gen_id).join("manifest.json"),
                &m_bytes
            )
            .is_ok()
        );

        let archive = OfflineArchive::open(out_dir.to_str().unwrap_or(""), Some(gen_id), None);
        assert!(archive.is_ok());
        let Ok(archive) = archive else { return };

        // 1001 excluded from albums, id/title, AND id/barcode.
        assert_eq!(
            archive
                .get_json::<AlbumRecord>(NamespaceId::Albums, b"dr:1001")
                .ok()
                .flatten(),
            None,
            "{label}: dr:1001 must be absent from albums"
        );
        for key in title_index_keys("Solo Act", "Unclassed EP") {
            assert_eq!(
                archive
                    .get_json::<TitleRecord>(NamespaceId::IdTitle, &key)
                    .ok()
                    .flatten(),
                None,
                "{label}: dr:1001 must be absent from id/title"
            );
        }
        assert_eq!(
            archive
                .get_json::<BarcodeRecord>(NamespaceId::IdBarcode, b"111111111111")
                .ok()
                .flatten(),
            None,
            "{label}: dr:1001 must be absent from id/barcode"
        );

        // 1002 included in albums, id/title, AND id/barcode.
        assert!(
            archive
                .get_json::<AlbumRecord>(NamespaceId::Albums, b"dr:1002")
                .ok()
                .flatten()
                .is_some(),
            "{label}: dr:1002 must exist in albums"
        );
        let tkeys = title_index_keys("Solo Act", "Classed EP");
        assert!(!tkeys.is_empty());
        let trec = archive
            .get_json::<TitleRecord>(NamespaceId::IdTitle, &tkeys[0])
            .ok()
            .flatten();
        assert!(
            trec.is_some_and(|r| r.c.iter().any(|c| c.id == "dr:1002")),
            "{label}: dr:1002 must exist in id/title"
        );
        let brec = archive
            .get_json::<BarcodeRecord>(NamespaceId::IdBarcode, b"222222222222")
            .ok()
            .flatten();
        assert!(
            brec.is_some_and(|r| r.c.iter().any(|c| c.id == "dr:1002")),
            "{label}: dr:1002 must exist in id/barcode"
        );
    }
}

#[test]
fn test_link_overrides_validation_conflicts_crosswalk_and_counter_recomputation() {
    let mb1 = "m:00000000-0000-0000-0000-000000000001";
    let mb2 = "m:00000000-0000-0000-0000-000000000002";

    // 1. Malformed endpoint IDs rejected.
    assert!(LinkOverrides::from_json_str(r#"{"force": [["m:missing", "dm:1"]]}"#).is_err());
    assert!(
        LinkOverrides::from_json_str(
            r#"{"force": [["m:00000000-0000-0000-0000-000000000001", "dm:001"]]}"#
        )
        .is_err()
    );
    assert!(
        LinkOverrides::from_json_str(
            r#"{"force": [["m:00000000-0000-0000-0000-000000000001", "dr:0"]]}"#
        )
        .is_err()
    );
    assert!(
        LinkOverrides::from_json_str(
            r#"{"deny": [["m:00000000-0000-0000-0000-00000000000A", "dm:1"]]}"#
        )
        .is_err()
    );

    // 2. Conflicting force entries rejected (same MB -> 2 DC, same DC -> 2 MB, force+deny).
    assert!(
        LinkOverrides::from_json_str(&format!(
            r#"{{"force": [["{mb1}", "dm:1"], ["{mb1}", "dm:2"]]}}"#
        ))
        .is_err()
    );
    assert!(
        LinkOverrides::from_json_str(&format!(
            r#"{{"force": [["{mb1}", "dm:1"], ["{mb2}", "dm:1"]]}}"#
        ))
        .is_err()
    );
    assert!(
        LinkOverrides::from_json_str(&format!(
            r#"{{"deny": [["{mb1}", "dm:1"]], "force": [["{mb1}", "dm:1"]]}}"#
        ))
        .is_err()
    );

    let mk = |key: &str, title: &str| DerivedCandidate {
        album_key: key.to_owned(),
        artist: "North Pier".to_owned(),
        title: title.to_owned(),
        track_titles: vec!["T1".into(), "T2".into()],
        track_durs_ms: vec![Some(180_000), Some(190_000)],
    };

    // 3. Nonexistent forced endpoints fail cleanly.
    let force_missing_mb =
        LinkOverrides::from_json_str(&format!(r#"{{"force": [["{mb2}", "dm:10"]]}}"#)).ok();
    assert!(force_missing_mb.is_some());
    if let Some(ov) = force_missing_mb {
        let err = match_derived_link_candidates(&[mk(mb1, "Same")], &[mk("dm:10", "Same")], &ov);
        assert!(err.is_err());
    }
    let force_missing_dc =
        LinkOverrides::from_json_str(&format!(r#"{{"force": [["{mb1}", "dm:99"]]}}"#)).ok();
    assert!(force_missing_dc.is_some());
    if let Some(ov) = force_missing_dc {
        let err = match_derived_link_candidates(&[mk(mb1, "Same")], &[mk("dm:10", "Same")], &ov);
        assert!(err.is_err());
    }

    // 4. Crosswalk conflict rejected.
    let force_valid =
        LinkOverrides::from_json_str(&format!(r#"{{"force": [["{mb1}", "dm:10"]]}}"#)).ok();
    assert!(force_valid.is_some());
    if let Some(ov) = force_valid {
        let mut ctx = OverrideValidationContext::default();
        ctx.existing_mb_keys.insert(mb1.to_owned());
        ctx.existing_dc_keys.insert("dm:10".to_owned());
        ctx.crosswalk_linked_mb_keys.insert(mb1.to_owned());
        assert!(match_derived_link_candidates_with_context(&[], &[], &ov, &ctx).is_err());

        let mut ctx2 = OverrideValidationContext::default();
        ctx2.existing_mb_keys.insert(mb1.to_owned());
        ctx2.existing_dc_keys.insert("dm:10".to_owned());
        ctx2.crosswalk_linked_dc_keys.insert("dm:10".to_owned());
        assert!(match_derived_link_candidates_with_context(&[], &[], &ov, &ctx2).is_err());
    }

    // 5. Forcing a link over an automatic link recomputes counters with zero double-counting.
    // Auto would match (mb1, dm:10), but force overrides mb1 -> dm:20.
    let force_replace =
        LinkOverrides::from_json_str(&format!(r#"{{"force": [["{mb1}", "dm:20"]]}}"#)).ok();
    assert!(force_replace.is_some());
    if let Some(ov) = force_replace {
        let res = match_derived_link_candidates(
            &[mk(mb1, "Auto Match")],
            &[mk("dm:10", "Auto Match"), mk("dm:20", "Other Title")],
            &ov,
        );
        assert!(res.is_ok(), "force replace failed: {res:?}");
        if let Ok(map) = res {
            assert_eq!(map.summary.accepted_auto_dm, 0);
            assert_eq!(map.summary.accepted_auto_dr, 0);
            assert_eq!(map.summary.accepted_override_force, 1);
            assert_eq!(map.summary.total_accepted, 1);
            assert!(!map.dc_master_to_mb_key.contains_key(&10));
            assert_eq!(
                map.dc_master_to_mb_key.get(&20).map(String::as_str),
                Some(mb1)
            );
        }
    }

    // Also verify replacing via Discogs endpoint (auto matches mb1 <-> dm:10, force mb2 <-> dm:10).
    let force_replace_dc =
        LinkOverrides::from_json_str(&format!(r#"{{"force": [["{mb2}", "dm:10"]]}}"#)).ok();
    assert!(force_replace_dc.is_some());
    if let Some(ov) = force_replace_dc {
        let res = match_derived_link_candidates(
            &[mk(mb1, "Auto Match"), mk(mb2, "Other Title")],
            &[mk("dm:10", "Auto Match")],
            &ov,
        );
        assert!(res.is_ok(), "force replace dc failed: {res:?}");
        if let Ok(map) = res {
            assert_eq!(map.summary.accepted_auto_dm, 0);
            assert_eq!(map.summary.accepted_override_force, 1);
            assert_eq!(map.summary.total_accepted, 1);
            assert!(!map.mb_to_link.contains_key(mb1));
            assert_eq!(
                map.dc_master_to_mb_key.get(&10).map(String::as_str),
                Some(mb2)
            );
        }
    }
}

#[test]
fn test_discogs_release_without_a_master_has_master_id_zero() {
    let tmp = tempfile::tempdir().ok();
    assert!(tmp.is_some());
    let Some(tmp) = tmp else { return };
    let path = tmp.path().join("releases.xml.gz");
    write_gz(
        &path,
        br#"<releases>
          <release id="40"><master_id is_main_release="false">0</master_id></release>
          <release id="41"><master_id is_main_release="true">88</master_id></release>
        </releases>"#,
    );
    let mut masters = Vec::new();
    let read = stream_discogs_releases_xml(&path, |r| {
        masters.push((r.release_id, r.master_id));
        Ok(())
    });
    assert!(read.is_ok(), "{read:?}");
    assert_eq!(masters, [(40, None), (41, Some(88))]);
}

#[test]
fn test_canonical_decimal_validation_wikidata_xml_and_duplicate_rejection() {
    let tmp = tempfile::tempdir().ok();
    assert!(tmp.is_some());
    let Some(tmp) = tmp else { return };

    // 1. 6-column Wikidata TSV ignores non-canonical `"00123"` and keeps canonical `"456"`.
    let wd_path = tmp.path().join("wd.tsv");
    let mb_u = "11111111-1111-1111-1111-111111111111";
    assert!(fs::write(&wd_path, format!("Q42\t{mb_u}\t00123|456\t\tExample\t1\n")).is_ok());
    let mut by_mb = std::collections::HashMap::new();
    let mut by_dc = std::collections::HashMap::new();
    let mut pairs = Vec::new();
    let loaded = load_wikidata_tsv_with_pairs(&wd_path, &mut by_mb, &mut by_dc, &mut pairs);
    assert!(loaded.is_ok());
    assert!(
        !by_dc.contains_key(&123),
        "non-canonical 00123 must be ignored"
    );
    assert!(by_dc.contains_key(&456));
    assert_eq!(pairs.len(), 1);
    assert_eq!(pairs[0].1, "456");

    // 2. XML rejects overflowing/non-canonical `<master_id>`, release `id`, artist `<id>`,
    //    and duplicate release IDs.
    let bad_xmls: [(&str, &[u8]); 6] = [
        (
            "overflow_master.xml.gz",
            b"<releases><release id=\"1\"><master_id>99999999999</master_id></release></releases>",
        ),
        (
            "leading_zero_master.xml.gz",
            b"<releases><release id=\"1\"><master_id>0012</master_id></release></releases>",
        ),
        (
            "leading_zero_rel.xml.gz",
            b"<releases><release id=\"001\"></release></releases>",
        ),
        (
            "overflow_rel.xml.gz",
            b"<releases><release id=\"99999999999\"></release></releases>",
        ),
        (
            "bad_artist_id.xml.gz",
            b"<releases><release id=\"1\"><extraartists><artist><id>009</id><name>X</name>\
              <role>Producer</role></artist></extraartists></release></releases>",
        ),
        (
            "dup_release.xml.gz",
            b"<releases><release id=\"5\"></release><release id=\"5\"></release></releases>",
        ),
    ];
    for (fname, payload) in bad_xmls {
        let p = tmp.path().join(fname);
        write_gz(&p, payload);
        let res = stream_discogs_releases_xml(&p, |_| Ok(()));
        assert!(res.is_err(), "{fname} should be rejected");
    }

    // 3. `assemble_album_from_frags` propagates duplicate release ID & duplicate track `seq`
    //    errors instead of silently deduplicating.
    let make_base_frags = |dup_rel: bool, dup_seq: bool| {
        let mut frags: Vec<(u8, Vec<u8>)> = Vec::new();
        let mut hdr = Vec::new();
        put_i32(&mut hdr, 1);
        put_i32(&mut hdr, 1);
        put_str(&mut hdr, "Dup Test");
        put_i32(&mut hdr, 2020);
        put_str(&mut hdr, "Album");
        put_u32(&mut hdr, 100);
        put_str(&mut hdr, "");
        frags.push((TAG_MB_HEADER, hdr));

        let push_rel = |f: &mut Vec<(u8, Vec<u8>)>| {
            let mut r = Vec::new();
            put_u32(&mut r, 1001);
            put_u32(&mut r, 100);
            put_str(&mut r, "50");
            f.push((TAG_DC_PART_RELEASE, r));
        };
        push_rel(&mut frags);
        if dup_rel {
            push_rel(&mut frags);
        }

        let push_tr = |f: &mut Vec<(u8, Vec<u8>)>| {
            let mut tr = Vec::new();
            put_u32(&mut tr, 1001);
            put_u32(&mut tr, 1);
            put_str(&mut tr, "1");
            put_str(&mut tr, "Track One");
            f.push((TAG_DC_PART_TRACK, tr));
        };
        push_tr(&mut frags);
        if dup_seq {
            push_tr(&mut frags);
        }

        let mut cr = Vec::new();
        put_u32(&mut cr, 1001);
        put_str(&mut cr, "");
        put_u32(&mut cr, 10);
        put_str(&mut cr, "Jane Doe");
        put_str(&mut cr, "Producer");
        put_str(&mut cr, "");
        frags.push((TAG_DC_PART_CREDIT, cr));
        frags
    };

    let dup_rel_frags = make_base_frags(true, false);
    let dup_rel_refs: Vec<(u8, &[u8])> = dup_rel_frags
        .iter()
        .map(|(t, b)| (*t, b.as_slice()))
        .collect();
    assert!(
        assemble_album_from_frags(
            "m:00000000-0000-0000-0000-000000000001",
            &dup_rel_refs,
            &SharedLookups::default()
        )
        .is_err(),
        "duplicate release id must return error"
    );

    let dup_seq_frags = make_base_frags(false, true);
    let dup_seq_refs: Vec<(u8, &[u8])> = dup_seq_frags
        .iter()
        .map(|(t, b)| (*t, b.as_slice()))
        .collect();
    assert!(
        assemble_album_from_frags(
            "m:00000000-0000-0000-0000-000000000001",
            &dup_seq_refs,
            &SharedLookups::default()
        )
        .is_err(),
        "duplicate track seq must return error"
    );
}

#[test]
fn test_ambiguous_discogs_artist_identity_agrees_across_redirects_people_and_credits() {
    let tmp = tempfile::tempdir().ok();
    assert!(tmp.is_some());
    let Some(tmp) = tmp else { return };

    let mb_a = "aaaaaaaa-0000-0000-0000-000000000001";
    let mb_b = "bbbbbbbb-0000-0000-0000-000000000002";
    let mb_c = "cccccccc-0000-0000-0000-000000000003";

    // Discogs artist 10: AMBIGUOUS in crosswalk (maps to BOTH mb_a and mb_b) -> stays `da:10`.
    // Discogs artist 20: AMBIGUOUS in Wikidata (no crosswalk; maps to mb_a & mb_b) -> `da:20`.
    // Discogs artist 30: UNAMBIGUOUS in crosswalk (maps ONLY to mb_c) -> merges into `a:<mb_c>`.
    let wd_path = tmp.path().join("wd_ambig.tsv");
    assert!(
        fs::write(
            &wd_path,
            format!(
                "Q101\t{mb_a}\t20\t\tArtist A\t1\n\
                 Q102\t{mb_b}\t20\t\tArtist B\t1\n"
            )
        )
        .is_ok()
    );

    let mock_psql = write_mock_psql(
        tmp.path(),
        &[
            (
                "FROM crosswalk.artist_mb_discogs",
                &format!("1\t{mb_a}\t10\n2\t{mb_b}\t10\n3\t{mb_c}\t30\n"),
            ),
            (
                "SELECT id, gid::text FROM mb.artist",
                &format!("1\t{mb_a}\n2\t{mb_b}\n3\t{mb_c}\n"),
            ),
            (
                "FROM mb.artist",
                &format!(
                    "1\t{mb_a}\tMB Artist A\tMB Artist A\t1\t0\t0\t0\t0\t0\t0\t0\tf\n\
                     2\t{mb_b}\tMB Artist B\tMB Artist B\t1\t0\t0\t0\t0\t0\t0\t0\tf\n\
                     3\t{mb_c}\tMB Artist C\tMB Artist C\t1\t0\t0\t0\t0\t0\t0\t0\tf\n"
                ),
            ),
            (
                "FROM discogs.artist",
                "10\tAmbig Crosswalk\n20\tAmbig Wikidata\n30\tUnique Crosswalk\n",
            ),
            (
                "FROM discogs.master m",
                "500\t5001\tAmbig LP\t2022\t{Jazz}\t{}\t{10}\t{Ambig Crosswalk}\n",
            ),
        ],
    );

    let rel_xml = tmp.path().join("rel_ambig.xml.gz");
    write_gz(
        &rel_xml,
        br#"<releases>
          <release id="5001">
            <title>Ambig LP</title><master_id>500</master_id><released>2022</released>
            <extraartists>
              <artist><id>10</id><name>Ambig Crosswalk</name><role>Producer</role></artist>
              <artist><id>20</id><name>Ambig Wikidata</name><role>Mixed By</role></artist>
              <artist><id>30</id><name>Unique Crosswalk</name><role>Recorded By</role></artist>
            </extraartists>
            <tracklist><track><position>1</position><title>T1</title></track></tracklist>
          </release>
          <release id="5002">
            <title>Ambig LP</title><master_id>500</master_id><released>2022</released>
            <extraartists>
              <artist><id>10</id><name>Ambig Crosswalk</name><role>Producer</role></artist>
              <artist><id>20</id><name>Ambig Wikidata</name><role>Mixed By</role></artist>
              <artist><id>30</id><name>Unique Crosswalk</name><role>Recorded By</role></artist>
            </extraartists>
            <tracklist><track><position>1</position><title>T1</title></track></tracklist>
          </release>
        </releases>"#,
    );

    let art_xml = tmp.path().join("art_ambig.xml.gz");
    write_gz(
        &art_xml,
        br#"<artists>
          <artist>
            <id>10</id><name>Ambig Crosswalk</name>
            <namevariations><name>AC Alt</name></namevariations>
            <aliases><name id="101"/></aliases>
          </artist>
          <artist>
            <id>20</id><name>Ambig Wikidata</name>
            <namevariations><name>AW Alt</name></namevariations>
            <aliases><name id="201"/></aliases>
          </artist>
          <artist>
            <id>30</id><name>Unique Crosswalk</name>
            <namevariations><name>UC Alt</name></namevariations>
            <aliases><name id="301"/></aliases>
          </artist>
        </artists>"#,
    );

    let pg = PgClient::new(mock_psql.to_string_lossy().as_ref());
    let lookups = SharedLookups::load(
        &pg,
        LookupNeeds::for_namespaces(&[
            NamespaceId::Albums,
            NamespaceId::People,
            NamespaceId::Redirects,
        ]),
        Some(&wd_path),
        &CodeLinkVerdicts::default(),
    );
    assert!(lookups.is_ok(), "lookups failed: {lookups:?}");
    let Ok(lookups) = lookups else { return };

    assert_eq!(lookups.resolve_discogs_artist_mb_gid(10), None);
    assert_eq!(lookups.resolve_discogs_artist_mb_gid(20), None);
    assert!(lookups.resolve_discogs_artist_mb_gid(30).is_some());

    let out_dir = tmp.path().join("out");
    let work_dir = tmp.path().join("work");
    let gen_id = "2026-12";
    let blob_store = BlobStore::new(&out_dir).ok();
    assert!(blob_store.is_some());
    let Some(blob_store) = blob_store else { return };

    let red_out = build_redirects_with_shards(
        &pg,
        &lookups,
        &DerivedLinksMap::default(),
        &out_dir,
        &work_dir,
        gen_id,
        1,
        &blob_store,
        Some(16),
    );
    assert!(red_out.is_ok());
    let Ok((red_meta, _, _)) = red_out else {
        return;
    };

    let alb_out = build_albums_with_shards(
        &pg,
        &lookups,
        &DerivedLinksMap::default(),
        None,
        Some(&rel_xml),
        LinkLog::default(),
        true,
        &out_dir,
        &work_dir,
        gen_id,
        1,
        &blob_store,
        16,
        16,
    );
    assert!(alb_out.is_ok(), "albums failed: {alb_out:?}");
    let Ok(alb_out) = alb_out else { return };
    assert!(alb_out.people_frags_dir.is_some());
    let Some(frags_dir) = alb_out.people_frags_dir else {
        return;
    };

    let ppl_out = build_people_with_shards(
        &pg,
        &lookups,
        None,
        Some(&art_xml),
        frags_dir,
        alb_out.credited_dc_artists,
        &out_dir,
        &work_dir,
        gen_id,
        1,
        &blob_store,
        16,
    );
    assert!(ppl_out.is_ok(), "people failed: {ppl_out:?}");
    let Ok(ppl_out) = ppl_out else { return };

    let mut namespaces = BTreeMap::new();
    namespaces.insert(NamespaceId::Redirects.as_u16().to_string(), red_meta);
    namespaces.insert(NamespaceId::Albums.as_u16().to_string(), alb_out.albums.0);
    namespaces.insert(NamespaceId::People.as_u16().to_string(), ppl_out.meta);
    let manifest = Manifest {
        schema_version: CLIENT_MAX_SCHEMA,
        generation_id: gen_id.to_owned(),
        unicode_version: ATLAS_UNICODE_VERSION.to_owned(),
        created_at_unix: 1_796_083_200,
        namespaces,
        blobs: BTreeMap::new(),
        changed_in_gen: None,
    };
    let m_bytes = serde_json::to_vec_pretty(&manifest).unwrap_or_default();
    assert!(
        write_atomic(
            &out_dir.join("v1").join(gen_id).join("manifest.json"),
            &m_bytes
        )
        .is_ok()
    );

    let archive = OfflineArchive::open(out_dir.to_str().unwrap_or(""), Some(gen_id), None);
    assert!(archive.is_ok());
    let Ok(archive) = archive else { return };

    // Redirects: NO redirect for da:10 or da:20; redirect present for da:30 -> a:<mb_c>.
    assert_eq!(
        archive
            .get_json::<RedirectRecord>(NamespaceId::Redirects, b"da:10")
            .ok()
            .flatten(),
        None
    );
    assert_eq!(
        archive
            .get_json::<RedirectRecord>(NamespaceId::Redirects, b"da:20")
            .ok()
            .flatten(),
        None
    );
    assert_eq!(
        archive
            .get_json::<RedirectRecord>(NamespaceId::Redirects, b"da:30")
            .ok()
            .flatten()
            .and_then(|r| r.to),
        Some(format!("a:{mb_c}"))
    );

    // People: da:10 and da:20 both emit their own cards with header, nv, dc_g, and dc credits!
    for (da_key, exp_name, exp_nv, exp_alias, exp_role) in [
        ("da:10", "Ambig Crosswalk", "AC Alt", 101u32, "p"),
        ("da:20", "Ambig Wikidata", "AW Alt", 201u32, "m"),
    ] {
        let p = archive
            .get_json::<PersonRecord>(NamespaceId::People, da_key.as_bytes())
            .ok()
            .flatten();
        assert!(p.is_some(), "{da_key} card must exist");
        if let Some(card) = p {
            assert_eq!(card.n, exp_name);
            assert_eq!(card.nv, vec![exp_nv]);
            assert_eq!(
                card.dc_g.as_ref().map(|g| g.a.as_slice()),
                Some(&[exp_alias][..])
            );
            assert_eq!(card.dc.len(), 1);
            assert_eq!(card.dc[0]["r"], exp_role);
        }
    }

    // Unambiguous da:30 is suppressed as `da:30` and merged onto `a:<mb_c>`.
    assert_eq!(
        archive
            .get_json::<PersonRecord>(NamespaceId::People, b"da:30")
            .ok()
            .flatten(),
        None
    );
    let merged_c = archive
        .get_json::<PersonRecord>(NamespaceId::People, format!("a:{mb_c}").as_bytes())
        .ok()
        .flatten();
    assert!(merged_c.is_some());
    if let Some(c) = merged_c {
        assert_eq!(c.nv, vec!["UC Alt"]);
        assert_eq!(c.dc_g.as_ref().map(|g| g.a.as_slice()), Some(&[301u32][..]));
        assert_eq!(c.dc.len(), 1);
        assert_eq!(c.dc[0]["r"], "r");
        assert_eq!(c.dc_ids, vec![30]);
    }
}

#[test]
fn test_census_nested_track_lists_and_name_variations_thresholds() {
    let half_tracks = MAX_TRACKS_PARSE / 2;
    let half_credits = MAX_CREDITS_PARSE / 2;

    // 1. Nested `mb_p.l` inner track list at threshold (ok) vs threshold+1 (fails gate).
    let make_mb_album = |inner_len: usize, outer_len: usize| AlbumRecord {
        k: "mb".into(),
        t: "Census MB".into(),
        mb_p: Some(MbPart {
            r_roles: None,
            a: Vec::new(),
            c: BTreeMap::new(),
            cr: None,
            format_version: FORMAT_VERSION,
            l: (0..outer_len)
                .map(|i| {
                    if i == 0 {
                        (0..inner_len)
                            .map(|j| (format!("t{j}"), j as i64))
                            .collect()
                    } else {
                        vec![("x".into(), 0)]
                    }
                })
                .collect(),
            norm_version: NORM_VERSION,
            p: Vec::new(),
            r: Vec::new(),
            rr: None,
        }),
        ..AlbumRecord::default()
    };

    let mut c_ok = CorpusCensus::default();
    observe_album_census(&mut c_ok, &make_mb_album(half_tracks, 1), false, false);
    assert_eq!(c_ok.max_tracks_untruncated, half_tracks);
    assert!(c_ok.check_headroom_gate().is_ok());

    let mut c_fail = CorpusCensus::default();
    observe_album_census(
        &mut c_fail,
        &make_mb_album(half_tracks + 1, 1),
        false,
        false,
    );
    assert_eq!(c_fail.max_tracks_untruncated, half_tracks + 1);
    assert!(c_fail.check_headroom_gate().is_err());

    let mut c_outer_fail = CorpusCensus::default();
    observe_album_census(
        &mut c_outer_fail,
        &make_mb_album(1, half_tracks + 1),
        false,
        false,
    );
    assert_eq!(c_outer_fail.max_tracks_untruncated, half_tracks + 1);
    assert!(c_outer_fail.check_headroom_gate().is_err());

    // 2. Nested `dc_p.t` inner and outer track lists at threshold vs threshold+1.
    let make_dc_album = |inner_len: usize, outer_len: usize| AlbumRecord {
        k: "dm".into(),
        t: "Census DC".into(),
        dc_p: Some(DiscogsPart {
            r_roles: None,
            a: Vec::new(),
            e: vec![(0, 0, 1)],
            ei: None,
            en: None,
            format_version: FORMAT_VERSION,
            norm_version: NORM_VERSION,
            p: Vec::new(),
            s: vec![BTreeMap::new()],
            sr: None,
            t: (0..outer_len)
                .map(|i| {
                    if i == 0 {
                        (0..inner_len).map(|j| format!("t{j}")).collect()
                    } else {
                        vec!["x".into()]
                    }
                })
                .collect(),
        }),
        ..AlbumRecord::default()
    };

    let mut dc_ok = CorpusCensus::default();
    observe_album_census(&mut dc_ok, &make_dc_album(half_tracks, 1), false, false);
    assert_eq!(dc_ok.max_tracks_untruncated, half_tracks);
    assert!(dc_ok.check_headroom_gate().is_ok());

    let mut dc_inner_fail = CorpusCensus::default();
    observe_album_census(
        &mut dc_inner_fail,
        &make_dc_album(half_tracks + 1, 1),
        false,
        false,
    );
    assert!(dc_inner_fail.check_headroom_gate().is_err());

    let mut dc_outer_fail = CorpusCensus::default();
    observe_album_census(
        &mut dc_outer_fail,
        &make_dc_album(1, half_tracks + 1),
        false,
        false,
    );
    assert!(dc_outer_fail.check_headroom_gate().is_err());

    // 3. `person.nv` at `MAX_CREDITS_PARSE / 2` (ok) vs `+ 1` (fails) and truncated counter.
    let make_person = |nv_len: usize| PersonRecord {
        n: "NV Artist".into(),
        nv: (0..nv_len).map(|i| format!("v{i}")).collect(),
        ..PersonRecord::default()
    };
    let mut max_dg = 0usize;
    let mut trunc_dg = 0u64;

    let mut nv_ok = CorpusCensus::default();
    observe_person_census(
        &mut nv_ok,
        &make_person(half_credits),
        false,
        false,
        false,
        false,
        false,
        &mut max_dg,
        &mut trunc_dg,
    );
    assert_eq!(nv_ok.max_name_variations_untruncated, half_credits);
    assert_eq!(nv_ok.truncated_name_variations, 0);
    assert!(nv_ok.check_headroom_gate().is_ok());

    let mut nv_fail = CorpusCensus::default();
    observe_person_census(
        &mut nv_fail,
        &make_person(half_credits + 1),
        false,
        false,
        false,
        false,
        false,
        &mut max_dg,
        &mut trunc_dg,
    );
    assert_eq!(nv_fail.max_name_variations_untruncated, half_credits + 1);
    assert!(nv_fail.check_headroom_gate().is_err());

    let mut nv_trunc_c = CorpusCensus::default();
    observe_person_census(
        &mut nv_trunc_c,
        &make_person(half_credits),
        false,
        false,
        false,
        true,
        false,
        &mut max_dg,
        &mut trunc_dg,
    );
    assert_eq!(nv_trunc_c.truncated_name_variations, 1);
    assert_eq!(nv_trunc_c.max_name_variations_untruncated, 0);
    assert!(nv_trunc_c.check_headroom_gate().is_ok());
}

#[test]
fn test_two_cluster_title_remapped_voting_and_split_role_collapse() {
    // Cluster contains two track-list orderings over the same title set `{"a", "b"}`:
    //   t[0] = ["a", "b"] (1 edition, cnt=1)
    //   t[1] = ["b", "a"] (2 editions, cnt=2) -> canonical order is `t[1] = ["b", "a"]`!
    // Edition on t[0] has TWO split-role entries for person 0 under class "l" (Player):
    //   - role 1 on track 0 ("a")
    //   - role 2 on tracks 0 & 1 ("a", "b")
    //   Collapsed per edition => 1 vote for person 0 on titles {"a", "b"}.
    // Edition on t[0] ALSO has TWO split-role entries for person 1 (`Some([0])`, `Some([1])`):
    //   Collapsed per edition => 1/3 votes (< 50%), so person 1 MUST NOT be included!
    // Two editions on t[1] have person 0 under class "l" on track 1 (which is title "a"!):
    //   => 2 votes for person 0 on title {"a"}.
    // Total across 3 editions:
    //   - title "a" (index 1 in canonical t[1]=["b","a"]) gets 3/3 votes -> KEPT!
    //   - title "b" (index 0 in canonical t[1]=["b","a"]) gets 1/3 votes -> DROPPED!
    // Without title remapping and split-role collapse, raw indices would vote the wrong track!
    let mut s0 = BTreeMap::new();
    s0.insert(
        "l".to_owned(),
        vec![
            (0usize, Some(vec![0i64])),
            (0usize, Some(vec![0i64, 1i64])),
            (1usize, Some(vec![0i64])),
            (1usize, Some(vec![1i64])),
        ],
    );
    let mut s1 = BTreeMap::new();
    s1.insert("l".to_owned(), vec![(0usize, Some(vec![1i64]))]);

    let dc_p = DiscogsPart {
        r_roles: Some(vec!["Acoustic Guitar".into(), "Guitar".into()]),
        a: vec!["10".into()],
        e: vec![(0, 0, 1), (1, 1, 2)],
        ei: None,
        en: None,
        format_version: FORMAT_VERSION,
        norm_version: NORM_VERSION,
        p: vec![
            ("100".into(), "Alex".into(), Vec::new()),
            ("101".into(), "Split Only Once".into(), Vec::new()),
        ],
        s: vec![s0, s1],
        sr: None,
        t: vec![vec!["a".into(), "b".into()], vec!["b".into(), "a".into()]],
    };

    let bytes = encode_two_cluster_fallback(&dc_p);
    assert!(bytes.is_ok());
    let Ok(bytes) = bytes else { return };
    let val: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();

    // Canonical cluster track list is t[1] = ["b", "a"].
    assert_eq!(val["t"][0], json!(["b", "a"]));
    // Cluster 0 consensus for class "l": person 0 scoped strictly to index 1 (title "a")!
    assert_eq!(val["clusters"][0]["l"], json!([[0, [1]]]));
    // Studio fallback track list is union `["a", "b"]`, where title "a" is at index 0!
    assert_eq!(val["t"][1], json!(["a", "b"]));
    assert_eq!(val["clusters"][1]["l"], json!([[0, [0]]]));
}

#[test]
fn test_crosswalk_mn_and_lone_release_routed_vs_emitted_telemetry() {
    let tmp = tempfile::tempdir().ok();
    assert!(tmp.is_some());
    let Some(tmp) = tmp else { return };

    let rg1 = "11111111-0000-0000-0000-000000000001";
    let rg2 = "22222222-0000-0000-0000-000000000002";
    // Master 50 is canonical for BOTH rg1 and rg2 (M:N -> mn_routed_rgs = 2).
    // Lone release 9001 is ALSO crosswalk-linked to rg1, so rg1 has a canonical master
    // (master 50 wins selector over lone release 9001!).
    // Release 301 of rg3 was read as the same as 9001, so rg3 has its credits from it.
    // Therefore: lone_release_routed_rgs == 2, lone_release_emitted_rgs == 1,
    // mn_routed_rgs == 2, mn_emitted_rgs == 2.
    let (rg3, rel3) = (album_gid(3), release_gid(301));
    let read = print("RG Three", "T1");
    let same = format!("{rg3}\tdr:9001\tsame\t{TWO}\t{rel3}\t9001\t{read}\t{read}\t\n");
    let verdicts = CodeLinkVerdicts::parse(&format!("{VERDICT_HEADER}{same}"));
    assert!(verdicts.is_ok(), "{verdicts:?}");
    let mock_psql = write_mock_psql(
        tmp.path(),
        &[
            (
                "FROM crosswalk.release_group_mb_discogs",
                &format!("1\t{rg1}\t50\tt\t2\tt\n2\t{rg2}\t50\tt\t1\tt\n"),
            ),
            (
                "ORDER BY x.by_url DESC",
                "101\t33333333-0000-0000-0000-000000000003\t9001\t1\t0\n",
            ),
            (
                "WHERE r.gid = ANY",
                &format!("{rel3}\t301\t3\t{rg3}\tRG Three\tt\tT1\n"),
            ),
            (
                "WHERE d.id = ANY",
                "9001\t9001\t0\tdr:9001\tRG Three\tt\tT1\n",
            ),
            (
                "SELECT id, gid::text FROM mb.release_group",
                &format!("1\t{rg1}\n2\t{rg2}\n3\t{rg3}\n"),
            ),
            (
                "SELECT id, release_group FROM mb.release",
                "101\t1\n301\t3\n",
            ),
            (
                "FROM mb.release_group rg LEFT JOIN rep",
                &[(1, rg1), (2, rg2), (3, &rg3)]
                    .map(|(n, gid)| format!("{n}\t{gid}\tRG\t0\t0\t2020\t0\t\n"))
                    .concat(),
            ),
            (
                "FROM discogs.master m",
                "50\t5001\tShared Master\t2020\t{}\t{}\t{}\t{}\n",
            ),
        ],
    );

    let dc_xml = tmp.path().join("mn_lone.xml.gz");
    write_gz(
        &dc_xml,
        br#"<releases>
          <release id="5001">
            <title>Shared Master</title><master_id>50</master_id><released>2020</released>
            <extraartists>
              <artist><id>70</id><name>Master Prod</name><role>Producer</role></artist>
            </extraartists>
            <tracklist><track><position>1</position><title>T1</title></track></tracklist>
          </release>
          <release id="9001">
            <title>Crosswalk Lone</title><released>2020</released>
            <extraartists>
              <artist><id>71</id><name>Lone Eng</name><role>Recorded By</role></artist>
            </extraartists>
            <tracklist><track><position>1</position><title>T1</title></track></tracklist>
          </release>
        </releases>"#,
    );

    let pg = PgClient::new(mock_psql.to_string_lossy().as_ref());
    let lookups = SharedLookups::load(
        &pg,
        LookupNeeds::for_namespaces(&[NamespaceId::Albums]),
        None,
        &verdicts.unwrap_or_default(),
    );
    assert!(lookups.is_ok(), "lookups failed: {lookups:?}");
    let Ok(lookups) = lookups else { return };

    let out_dir = tmp.path().join("out");
    let work_dir = tmp.path().join("work");
    let blob_store = BlobStore::new(&out_dir).ok();
    assert!(blob_store.is_some());
    let Some(blob_store) = blob_store else { return };

    let res = build_albums_with_shards(
        &pg,
        &lookups,
        &DerivedLinksMap::default(),
        None,
        Some(&dc_xml),
        LinkLog::default(),
        false,
        &out_dir,
        &work_dir,
        "2026-12",
        1,
        &blob_store,
        16,
        16,
    );
    assert!(res.is_ok(), "albums failed: {res:?}");
    let Ok(out) = res else { return };

    let mn = &out.credits_telemetry.crosswalk_mn;
    assert_eq!(mn.mn_routed_rgs, 2);
    assert_eq!(mn.mn_emitted_rgs, 2);
    assert_eq!(mn.lone_releases_linked_to_rg, 1);
    assert_eq!(mn.lone_release_routed_rgs, 2);
    assert_eq!(mn.lone_release_emitted_rgs, 1);
    assert_eq!(mn.rgs_with_lone_release_selector, 1);
}

fn track_list(tracks: &[(&str, u32)]) -> TrackList {
    let mut list = TrackList::default();
    for &(title, secs) in tracks {
        list.push(title, secs * 1_000);
    }
    list
}

#[test]
fn test_code_link_needs_track_lists_or_names_to_agree() {
    let album = [
        ("Harbour", 200),
        ("Low Tide", 185),
        ("Gulls (live)", 240),
        ("Mole", 95),
    ];
    let other = [
        ("Engine", 310),
        ("Piston", 260),
        ("Cam", 199),
        ("Belt", 120),
    ];
    let untimed = [("a", 0), ("b", 0), ("c", 0), ("d", 0)];
    let mb = track_list(&album);
    let backed = |mb_title: &str, dc_title: &str, artist: bool, dc: &[(&str, u32)]| {
        code_link_backing(&[mb_title], &[dc_title], artist, &mb, &track_list(dc)).is_some()
    };

    // The same titles are enough, however the album and artist are written.
    assert!(backed("Harbour Songs", "港の歌", false, &album));
    // Half of the longer list, not of the shorter: a box that holds the album is not the album.
    let half = [&album[..2], &other[..2]].concat();
    assert!(backed("Harbour Songs", "Engine Room", false, &half));
    let boxed = [&album[..], &other[..], &[("Valve", 100)]].concat();
    let box_title = "Harbour Songs + Engine";
    assert!(!backed("Harbour Songs", box_title, true, &boxed));

    // Translated track titles: the lengths decide, whatever the names say.
    let translated = [("港", 201), ("引き潮", 184), ("鴎", 239), ("防波堤", 96)];
    assert!(backed("Harbour Songs", "港の歌", false, &translated));
    let one_fits = [("Engine", 200), ("Piston", 0), ("Cam", 0), ("Belt", 0)];
    assert!(!backed("Harbour Songs", "Engine Room", false, &one_fits));
    let one_of_four = [
        ("Engine", 200),
        ("Piston", 260),
        ("Cam", 199),
        ("Belt", 120),
    ];
    assert!(!backed("Harbour Songs", "Engine Room", false, &one_of_four));

    // Nothing but the code.
    assert!(!backed("Harbour Songs", "Engine Room", false, &other));
    // One title inside the other, but only with the same number of tracks.
    let both = "Harbour Songs = 港の歌";
    assert!(backed("Harbour Songs", both, false, &untimed));
    assert!(!backed("Harbour Songs", both, false, &untimed[..3]));
    // Either side of "A = B" can be the title.
    assert!(backed(
        "Harbour Songs II",
        "港の歌 = Harbour Songs",
        false,
        &untimed
    ));
    // Only Discogs writes titles that way, so one here is a title of its own.
    assert!(!backed("Love Bell = 愛", "Love Bell Two", false, &untimed));
    // Two letters inside another title are chance.
    assert!(!backed("Up", "Upper Engine Room", false, &untimed));

    // The same artist needs a word in common, or a title in another script.
    let reordered = "Songs of the Harbour";
    assert!(backed(reordered, "Harbour Songs", true, &untimed));
    assert!(!backed(reordered, "Harbour Songs", false, &untimed));
    assert!(backed("Harbour Songs", "港の歌", true, &untimed));
    assert!(!backed("Harbour Songs", "Engine Room", true, &untimed));
    // An accent is not another script, and neither are two titles in Chinese.
    assert!(!backed("Harbour Songs", "Engine Røom", true, &untimed));
    assert!(!backed("假行僧", "紅旗下的蛋", true, &untimed));
    // It never outweighs lengths that are all off.
    assert!(!backed(reordered, "Harbour Songs", true, &other));

    // Without a track list on one side only a title can speak for the pair.
    assert!(backed("The Lighthouse: Part One", "Part One", false, &[]));
    assert!(!backed("Harbour Songs", reordered, true, &[]));

    // Two singles by one artist: an equal track count says nothing.
    let singles = |dc_title: &str| {
        let (mb, dc) = (track_list(&[("Harbour", 0)]), track_list(&[("Engine", 0)]));
        code_link_backing(&["Harbour Bell"], &[dc_title], true, &mb, &dc).is_some()
    };
    assert!(!singles("Engine Bell"));
    assert!(singles("Harbour Bell (radio edit)"));
}

#[test]
fn test_code_link_running_time_needs_a_name() {
    let mb = track_list(&[
        ("Suite: I. Dawn", 200),
        ("Suite: II. Noon", 185),
        ("Suite: III. Dusk", 240),
        ("Mole", 95),
    ]);
    let backed = |dc_title: &str, artist: bool, dc: &TrackList| {
        code_link_backing(&["Harbour Suite / Mole"], &[dc_title], artist, &mb, dc).is_some()
    };
    let grouped = track_list(&[("Harbour Suite", 625), ("The Mole", 96)]);
    assert!(backed("Harbour Suite", false, &grouped));
    assert!(backed("The Mole and the Harbour", true, &grouped));
    assert!(!backed("Engine Room", true, &grouped));
    assert!(!backed("The Mole and the Harbour", false, &grouped));
    let longer = track_list(&[("Harbour Suite", 650), ("The Mole", 96)]);
    assert!(!backed("Harbour Suite", false, &longer));

    // Only the heading is timed, or it and the rows below it both are.
    let mut heading_only =
        track_list(&[("Dawn", 0), ("Noon", 0), ("Dusk", 0), ("a", 0), ("b", 96)]);
    heading_only.push_heading(625_000);
    assert!(backed("Harbour Suite", false, &heading_only));
    let mut both = track_list(&[
        ("Dawn", 200),
        ("Noon", 185),
        ("Dusk", 240),
        ("a", 40),
        ("b", 55),
    ]);
    both.push_heading(625_000);
    assert!(backed("Harbour Suite", false, &both));

    // Where every track has a length, the headings only repeat it.
    let mut half_the_tracks = track_list(&[("Dawn", 200), ("Noon", 160)]);
    half_the_tracks.push_heading(360_000);
    assert!(!backed("Harbour Suite", false, &half_the_tracks));
    // Too few lengths to say how long it runs.
    let box_set = track_list(&[("Dawn", 720), ("Noon", 0), ("Dusk", 0)]);
    assert!(!backed("Harbour Suite", false, &box_set));

    // As many tracks and the same total, but not one length that is near.
    let shuffled = track_list(&[("a", 95), ("b", 240), ("c", 185), ("d", 200)]);
    assert!(!backed("The Mole and the Harbour", true, &shuffled));
    // Another master may be a little longer throughout.
    let mb_long = [("Dawn", 400), ("Noon", 600), ("Dusk", 500)];
    let dc_long = |extra: u32| [("a", 400 + extra), ("b", 600 + extra), ("c", 500 + extra)];
    let same_artist = |mb: &[(&str, u32)], dc: &[(&str, u32)]| {
        let (mb, dc) = (track_list(mb), track_list(dc));
        code_link_backing(&["Harbour Bell"], &["Engine Bell"], true, &mb, &dc).is_some()
    };
    assert!(same_artist(&mb_long, &dc_long(7)));
    assert!(!same_artist(&mb_long, &dc_long(20)));
    // One track each says nothing beyond its own length.
    assert!(same_artist(&[("Harbour", 600)], &[("Engine", 603)]));
    assert!(!same_artist(&[("Harbour", 600)], &[("Engine", 606)]));

    // A length MusicBrainz lacks leaves no total to compare.
    let partly_timed = track_list(&[("Dawn", 625), ("Mole", 0), ("Coda", 96)]);
    assert!(
        !code_link_backing(
            &["Harbour Suite"],
            &["Harbour Suite, Mole"],
            true,
            &partly_timed,
            &grouped,
        )
        .is_some()
    );
}

#[test]
fn test_code_link_track_titles_placeholders_and_translations() {
    let backed = |mb: &[(&str, u32)], dc: &[(&str, u32)]| {
        let titles = (["Harbour Songs"], ["Engine Room"]);
        code_link_backing(
            &titles.0,
            &titles.1,
            false,
            &track_list(mb),
            &track_list(dc),
        )
        .is_some()
    };
    // A placeholder on both sides is no title in common, whatever the number of tracks.
    assert!(!backed(&[("[untitled]", 0); 9], &[("Untitled", 0); 2]));
    assert!(!backed(&[("[untitled]", 0); 2], &[("Untitled", 0); 2]));

    // Either side of "A = B" can match.
    let mb = [("引き潮", 0), ("Mole", 0)];
    let dc = [("Hikishio = 引き潮", 0), ("Mole = 防波堤", 0), ("Bonus", 0)];
    assert!(backed(&mb, &dc));
    assert!(!backed(&mb, &[("Engine = 機関", 0), ("Cam = カム", 0)]));
    // One Discogs track is one match, though both its sides are tracks here.
    let mb = [("Blue", 0), ("Bleu", 0), ("Red", 0), ("Gold", 0)];
    let dc = [("Blue = Bleu", 0), ("Day", 0), ("Night", 0), ("Sky", 0)];
    assert!(!backed(&mb, &dc));
}

#[test]
fn test_lookups_drop_refused_code_links_and_rank_on_the_rest() {
    let tmp = tempfile::tempdir().ok();
    assert!(tmp.is_some());
    let Some(tmp) = tmp else { return };
    let rg = |n: u8| format!("{n}{n}{n}{n}{n}{n}{n}{n}-0000-0000-0000-000000000000");
    let rel = |n: u8| format!("{n}{n}{n}{n}{n}{n}{n}{n}-1111-1111-1111-111111111111");

    // rg1: master 50 (two pairs, both refused) outranks 51, which is right.
    // rg2: master 50 only, refused. rg3: 52 by its own URL, though its pair is refused.
    // rg4: 53 has three pairs, two refused; 54 has two good ones.
    // rg6 and rg7 share 55: rg6 with three pairs, two refused, and rg7 with two good ones.
    // rg8 and rg9: 56 is backed by running time alone, 57 is not.
    // Lone release 901 is refused for rg2 and right for rg5.
    let crosswalk_rg: String = [
        (1, 50, 'f', 2),
        (1, 51, 'f', 1),
        (2, 50, 'f', 1),
        (3, 52, 't', 1),
        (4, 53, 'f', 3),
        (4, 54, 'f', 2),
        (6, 55, 'f', 3),
        (7, 55, 'f', 2),
        (8, 56, 'f', 1),
        (9, 57, 'f', 1),
    ]
    .iter()
    .map(|&(n, mid, url, pairs)| format!("{n}\t{}\t{mid}\t{url}\t{pairs}\tt\n", rg(n)))
    .collect();
    let crosswalk_rel = format!("12\t{}\t901\t2\t0\n15\t{}\t901\t5\t0\n", rel(2), rel(5));
    let pairs: String = [
        (11, 501, 1, 50, false),
        (11, 502, 1, 50, false),
        (11, 511, 1, 51, true),
        (12, 501, 2, 50, false),
        (13, 521, 3, 52, false),
        (14, 531, 4, 53, false),
        (14, 532, 4, 53, false),
        (14, 533, 4, 53, true),
        (14, 541, 4, 54, true),
        (14, 542, 4, 54, true),
        (16, 551, 6, 55, false),
        (16, 552, 6, 55, false),
        (16, 553, 6, 55, true),
        (17, 553, 7, 55, true),
        (17, 554, 7, 55, true),
        (18, 561, 8, 56, true),
        (19, 571, 9, 57, true),
        (12, 901, 2, 0, false),
    ]
    .iter()
    .map(|(rel, rid, rg, mid, right)| {
        let dc_title = if *right {
            "Harbour Songs"
        } else {
            "Engine Room"
        };
        format!("{rel}\t{rid}\t{rg}\t{mid}\tHarbour Songs\tHarbour Songs\t{dc_title}\t\tf\n")
    })
    .collect();
    let mock_psql = write_mock_psql(
        tmp.path(),
        &[
            (
                "FROM mb.track t JOIN mb.medium m",
                "18\tDawn\t200000\n18\tNoon\t185000\n19\tDawn\t200000\n19\tNoon\t185000\n",
            ),
            (
                "FROM discogs.release_track",
                "561\tSuite\t385\tf\n561\tI\t0\tt\n571\tSuite\t300\tf\n571\tI\t0\tt\n",
            ),
            (
                // Various, Unknown Artist and No Artist are nobody's records in common.
                "AND dc.id NOT IN (194, 355, 118760))",
                &pairs,
            ),
            ("FROM crosswalk.release_group_mb_discogs", &crosswalk_rg),
            ("ORDER BY x.by_url DESC", &crosswalk_rel),
        ],
    );
    let pg = PgClient::new(mock_psql.to_string_lossy().as_ref());
    let needs = LookupNeeds {
        crosswalk_rg: true,
        crosswalk_rel: true,
        ..LookupNeeds::default()
    };
    let lookups = SharedLookups::load(&pg, needs, None, &CodeLinkVerdicts::default());
    assert!(lookups.is_ok(), "lookups failed: {lookups:?}");
    let Ok(lookups) = lookups else { return };

    let masters: BTreeMap<i32, u32> = lookups.mb_rg_id_to_dc_master.into_iter().collect();
    let expected = [(1, 51), (3, 52), (4, 54), (6, 55), (7, 55), (8, 56)];
    assert_eq!(masters, BTreeMap::from(expected));
    assert_eq!(
        lookups.dc_master_to_rg_gid.get(&55).copied(),
        parse_uuid_bytes(&rg(7)).ok()
    );
    assert!(!lookups.dc_master_to_rg_gid.contains_key(&50));
    assert!(!lookups.dc_master_to_rg_gids.contains_key(&50));
    assert_eq!(lookups.dc_rel_to_mb_rel_id.get(&901), Some(&15));
    assert_eq!(lookups.crosswalk_mn.refused_code_pairs, 10);
    assert_eq!(lookups.crosswalk_mn.refused_code_masters, 3);
    assert_eq!(
        lookups.refused_code_links.to_tsv().lines().nth(1),
        Some("11\t501")
    );
}

#[test]
fn test_code_link_backing_tells_strong_evidence_from_weak() {
    let mb = track_list(&[
        ("Harbour", 0),
        ("Low Tide", 0),
        ("Gulls", 0),
        ("Mole", 0),
        ("Rope", 0),
    ]);
    let backing = |title: &str, artist: bool, dc: &[(&str, u32)]| {
        code_link_backing(&["Harbour Songs"], &[title], artist, &mb, &track_list(dc))
    };
    let three = [("Harbour", 0), ("Low Tide", 0), ("Gulls", 0)];
    let with = |more: &[(&'static str, u32)]| [&three[..], more].concat();

    let four = with(&[("Mole", 0)]);
    assert_eq!(backing("Engine", false, &four), Some(Backing::Tracks));
    let three_of_five = with(&[("Cam", 0), ("Belt", 0)]);
    assert_eq!(
        backing("Engine", false, &three_of_five),
        Some(Backing::Tracks)
    );
    // The same share is weak when the lists are not equally long.
    assert_eq!(backing("Engine", false, &three), Some(Backing::SomeTracks));
    let others = [("a", 0), ("b", 0), ("c", 0), ("d", 0), ("e", 0)];
    assert_eq!(
        backing("Harbour Songs II", false, &others),
        Some(Backing::TitleAndCount)
    );
    assert_eq!(
        backing("Songs of the Harbour", true, &others),
        Some(Backing::ArtistAndCount)
    );
    assert_eq!(
        backing("Harbour Songs II", false, &[]),
        Some(Backing::TitleAlone)
    );
    assert_eq!(backing("Engine", false, &others), None);

    // An equal count and a name are enough with a barcode, not with a catalogue number.
    assert!(!Backing::TitleAndCount.is_weak(true));
    assert!(Backing::TitleAndCount.is_weak(false));
    assert!(!Backing::Tracks.is_weak(false));
    assert!(Backing::SomeTracks.is_weak(true));
}

/// Invented records and what links them.
#[derive(Clone, Default)]
struct World {
    /// Release, its album, its title, its tracks.
    mb: Vec<(i32, i32, &'static str, &'static str)>,
    /// Release, its master or 0, its title, its tracks.
    dc: Vec<(u32, u32, &'static str, &'static str)>,
    /// MusicBrainz release, Discogs release, and what they share: a `url` or, for a
    /// code, any of `barcode`, `artist` and `title`.
    pairs: Vec<(i32, u32, &'static str)>,
    /// Album and master that a URL on the album links.
    album_urls: Vec<(i32, u32)>,
}

const VERDICT_HEADER: &str = "rg_gid\tentry\tverdict\tread_by\tmb_release\tdc_release\t\
                              mb_print\tdc_print\tbetter\n";
const TWO: &str = "claude-opus+gpt-astra";

fn album_gid(rg: i32) -> String {
    format!("00000000-0000-0000-0000-{rg:012}")
}

fn release_gid(rel: i32) -> String {
    format!("11111111-0000-0000-0000-{rel:012}")
}

fn print(title: &str, tracks: &str) -> String {
    let mut print = Print::default();
    tracks.split('/').for_each(|t| print.add(t));
    print.with(title)
}

impl World {
    /// A row of the verdict file, read on two releases as they are now.
    fn row(&self, rel: i32, rid: u32, verdict: &str, read_by: &str, better: &str) -> String {
        let (Some(m), Some(d)) = (
            self.mb.iter().find(|m| m.0 == rel),
            self.dc.iter().find(|d| d.0 == rid),
        ) else {
            unreachable!("no such releases");
        };
        let entry = entry_key((d.1 > 0 && verdict != "edition").then_some(d.1), rid);
        let (rg, rel, mb, dc) = (
            album_gid(m.1),
            release_gid(rel),
            print(m.2, m.3),
            print(d.2, d.3),
        );
        format!("{rg}\t{entry}\t{verdict}\t{read_by}\t{rel}\t{rid}\t{mb}\t{dc}\t{better}\n")
    }

    fn mock(&self, dir: &Path) -> PathBuf {
        // Key, ID, parent, the parent's key, title, tracks.
        type Side = (String, i64, i64, String, &'static str, &'static str);
        let mb = self.mb.iter().map(|&(rel, rg, title, tracks)| -> Side {
            let (rel_gid, rg_gid) = (release_gid(rel), album_gid(rg));
            (rel_gid, rel.into(), rg.into(), rg_gid, title, tracks)
        });
        let dc = self.dc.iter().map(|&(rid, mid, title, tracks)| -> Side {
            let entry = entry_key((mid > 0).then_some(mid), rid);
            (
                rid.to_string(),
                rid.into(),
                mid.into(),
                entry,
                title,
                tracks,
            )
        });
        let (mb, dc): (Vec<Side>, Vec<Side>) = (mb.collect(), dc.collect());
        let sides = |rows: &[Side]| -> String {
            let row = |(key, id, parent, parent_key, title, tracks): &Side| -> String {
                let row = |t| format!("{key}\t{id}\t{parent}\t{parent_key}\t{title}\tt\t{t}\n");
                tracks.split('/').map(row).collect()
            };
            rows.iter().map(row).collect()
        };
        let heirs = |rows: &[Side]| -> String {
            let mut rows: Vec<Side> = rows.iter().filter(|s| s.2 > 0).cloned().collect();
            rows.sort_by_key(|s| (s.2, s.1));
            rows.dedup_by_key(|s| s.2);
            sides(&rows)
        };
        let tracks = |rows: &[Side], end: &str| -> String {
            let row = |(_, id, .., tracks): &Side| -> String {
                let row = |t| format!("{id}\t{t}\t0{end}\n");
                tracks.split('/').map(row).collect()
            };
            rows.iter().map(row).collect()
        };
        let (mut code_pairs, mut urls, mut shared) = (String::new(), String::new(), String::new());
        let mut releases = Vec::new();
        let mut masters: BTreeMap<(i32, u32), (char, u32)> = BTreeMap::new();
        for &(rel, rid, by) in &self.pairs {
            let (Some(m), Some(d)) = (
                self.mb.iter().find(|m| m.0 == rel),
                self.dc.iter().find(|d| d.0 == rid),
            ) else {
                continue;
            };
            let ((_, rg, title, _), (_, mid, dc_title, _)) = (*m, *d);
            let (rg_gid, rel_gid) = (album_gid(rg), release_gid(rel));
            let has = |what: &str| if by.contains(what) { 't' } else { 'f' };
            let (url, code, artist, same) =
                (has("url"), has("barcode"), has("artist"), has("title"));
            if url == 't' {
                urls += &format!("{rg}\t{mid}\t{rid}\n");
            } else if (artist, same) != ('t', 't') {
                code_pairs += &format!(
                    "{rel}\t{rid}\t{rg}\t{mid}\t{title}\t{title}\t{dc_title}\t\t{artist}\t\
                     {rg_gid}\t{rel_gid}\t{code}\t{same}\n"
                );
            }
            shared += &format!("{rid}\t{rg}\n");
            let line = format!("{rel}\t{rel_gid}\t{rid}\t{rg}\t{mid}\t{url}\n");
            releases.push((url == 'f', code == 'f', rel, rid, line));
            if mid > 0 {
                masters.entry((rg, mid)).or_insert(('f', 0)).1 += 1;
            }
        }
        for &(rg, mid) in &self.album_urls {
            masters.entry((rg, mid)).or_default().0 = 't';
            urls += &format!("{rg}\t{mid}\t0\n");
        }
        releases.sort();
        let master = |(&(rg, mid), &(url, n)): (&(i32, u32), &(char, u32))| {
            format!("{rg}\t{}\t{mid}\t{url}\t{n}\tt\n", album_gid(rg))
        };
        let map = |m: &(i32, i32, &str, &str)| format!("{}\t{}\n", m.0, m.1);
        write_mock_psql(
            dir,
            &[
                ("WHERE r.gid = ANY", &sides(&mb)),
                ("WHERE r.id IN (SELECT min", &heirs(&mb)),
                ("WHERE d.id = ANY", &sides(&dc)),
                ("WHERE d.id IN (SELECT min", &heirs(&dc)),
                ("x.discogs_release_id = ANY", &shared),
                ("WHERE x.by_url AND x.in_dump", &urls),
                ("FROM mb.track t JOIN mb.medium m", &tracks(&mb, "")),
                ("SELECT release_id, COALESCE", &tracks(&dc, "\tt")),
                (
                    "LEFT JOIN discogs.master m ON m.id = d.master_id",
                    &code_pairs,
                ),
                (
                    "FROM crosswalk.release_group_mb_discogs",
                    &masters.iter().map(master).collect::<String>(),
                ),
                (
                    "ORDER BY x.by_url DESC",
                    &releases.into_iter().map(|r| r.4).collect::<String>(),
                ),
                (
                    "SELECT id, release_group FROM mb.release",
                    &self.mb.iter().map(map).collect::<String>(),
                ),
            ],
        )
    }

    /// What the compiler makes of it with these rows of verdicts.
    fn with(&self, rows: &[&str]) -> Seen {
        let file = VERDICT_HEADER.to_owned() + &rows.concat();
        let verdicts = CodeLinkVerdicts::parse(&file);
        assert!(verdicts.is_ok(), "{verdicts:?}");
        let Ok(tmp) = tempfile::tempdir() else {
            unreachable!("no folder");
        };
        let pg = PgClient::new(self.mock(tmp.path()).to_string_lossy().as_ref());
        let needs = LookupNeeds {
            crosswalk_rg: true,
            crosswalk_rel: true,
            mb_rel_to_rg_id: true,
            ..LookupNeeds::default()
        };
        match SharedLookups::load(&pg, needs, None, &verdicts.unwrap_or_default()) {
            Ok(lookups) => Seen(lookups),
            Err(e) => unreachable!("lookups failed: {e}"),
        }
    }
}

struct Seen(SharedLookups);

impl Seen {
    fn master(&self, rg: i32) -> Option<u32> {
        self.0.mb_rg_id_to_dc_master.get(&rg).copied()
    }

    fn masters(&self) -> Vec<(i32, u32)> {
        let masters = &self.0.mb_rg_id_to_dc_master;
        let sorted: BTreeMap<i32, u32> = masters.iter().map(|(&a, &b)| (a, b)).collect();
        sorted.into_iter().collect()
    }

    /// The entry, the Discogs release and the reason of each line to read.
    fn listed(&self) -> Vec<String> {
        let to_read = self.0.code_links_to_read(&DerivedLinksMap::default());
        let lines = to_read.lines().skip(1).map(|l| {
            let c: Vec<&str> = l.split('\t').collect();
            [c[1], c[3], c[7]].join(" ")
        });
        lines.collect()
    }

    /// The rows of the file for next month.
    fn file(&self) -> String {
        let lines = self.0.verdicts.file.split_once('\n');
        lines.map(|l| l.1.to_owned()).unwrap_or_default()
    }
}

#[test]
fn test_verdicts_go_before_the_rule() {
    let mut w = World {
        mb: vec![
            (11, 1, "Harbour Songs", "Harbour"),
            (12, 2, "Harbour Songs", "Harbour"),
            (13, 3, "Best Of", "Harbour"),
            (14, 4, "Harbour Songs", "Harbour"),
            (15, 5, "Harbour Songs", "Harbour"),
            (16, 6, "Harbour Songs", "Harbour"),
            (17, 7, "Harbour Songs", "Harbour"),
            (27, 7, "Harbour Songs II", "Harbour"),
        ],
        dc: vec![
            (501, 50, "Engine Room", "A"),
            (502, 50, "Engine Room", "Piston"),
            (601, 60, "Harbour Songs II", "A"),
            (701, 70, "Best Of", "A/B"),
            (901, 0, "Engine Room", "A"),
            (801, 0, "Harbour Songs II", "A"),
            (902, 0, "Engine Room", "A"),
            (1001, 100, "Harbour Songs II", "A"),
            (903, 0, "Engine Room", "A"),
            (1101, 110, "Harbour Songs II", "A"),
            (1102, 110, "Harbour Songs II", "A"),
        ],
        // Album 1: both pairs refused, and the one with a barcode is to be read. 2 and 3
        // are kept, but on weak evidence. 4 has one refused lone release. 5 has a strong
        // one and a refused one whose artist agrees. 6 is like it, but has a master. 7 is
        // like 2, but another pair vouches for it.
        pairs: vec![
            (11, 501, "artist"),
            (11, 502, "artist barcode"),
            (12, 601, ""),
            (13, 701, "barcode title"),
            (14, 901, ""),
            (15, 801, "artist barcode"),
            (15, 902, "artist barcode"),
            (16, 1001, "artist barcode"),
            (16, 903, "artist barcode"),
            (17, 1101, ""),
            (27, 1102, "artist barcode title"),
        ],
        ..World::default()
    };
    let before = w.with(&[]);
    assert_eq!(before.masters(), [(2, 60), (3, 70), (6, 100), (7, 110)]);
    let all = [
        "dm:50 502 last link",
        "dm:60 601 title and count",
        "dm:70 701 same title",
        "dr:901 901 last link",
        "dr:902 902 refused, a name agrees",
    ];
    assert_eq!(before.listed(), all);

    let holds = w.row(12, 601, "holds", "claude-opus", "");
    let rows = [
        &*w.row(11, 502, "same", TWO, ""),
        &holds,
        &w.row(13, 701, "unclear", TWO, ""),
        &w.row(14, 901, "same", TWO, ""),
    ];
    let read = w.with(&rows);
    // "Unclear" leaves 70 to the rule. What was read is not listed again.
    assert_eq!(read.masters(), [(1, 50), (3, 70), (6, 100), (7, 110)]);
    assert_eq!(read.0.dc_rel_to_mb_rel_id.get(&901), Some(&14));
    assert_eq!(read.listed(), all[4..]);
    let refused = read.0.verdicts.on(2, "dm:60".to_owned());
    assert_eq!(refused, Verdict::Refused);

    // Case and punctuation are no change. Another track title is: "same" is read again
    // and stays, any other verdict hands the two back to the rule, and is read again.
    w.dc[1].3 = "PISTON!";
    assert_eq!(w.with(&rows).listed(), all[4..]);
    w.dc[1].3 = "Crankshaft";
    w.dc[2].3 = "Crankshaft";
    let edited = w.with(&rows);
    assert_eq!((edited.master(1), edited.master(2)), (Some(50), Some(60)));
    let again = ["dm:50 502 read before", "dm:60 601 read before"];
    assert_eq!(edited.listed(), [all[4], again[0], again[1]]);

    let twice = holds.replace("dm:60", "dm:61");
    for broken in [
        holds.replace("holds", "maybe"),
        holds.replace("\tclaude-opus", ""),
        holds.replace("claude-opus", "claude-opus+astra"),
        holds.replace("11111111-", "rel-"),
        format!("{holds}{twice}"),
        // Only a refusal can name a better entry.
        holds.replace("holds", "same").replace("\t\n", "\tdm:50\n"),
        holds.replace("\t\n", "\t50\n"),
    ] {
        assert!(CodeLinkVerdicts::parse(&format!("{VERDICT_HEADER}{broken}")).is_err());
    }
    assert!(CodeLinkVerdicts::parse(&holds).is_err());
}

/// Albums 1 and 2, masters 50 and 60, and lone release 901, all with the same track.
fn sea() -> World {
    World {
        mb: vec![
            (11, 1, "Sea", "Harbour"),
            (12, 1, "Sea", "Harbour"),
            (21, 2, "Sea", "Harbour"),
        ],
        dc: vec![
            (501, 50, "Sea", "Harbour"),
            (601, 60, "Sea", "Harbour"),
            (901, 0, "Sea", "Harbour"),
        ],
        ..World::default()
    }
}

#[test]
fn test_a_url_goes_only_for_a_better_match_on_either_side() {
    let stays = "dm:60 601 refused, but now has a URL";
    let better = "dm:50 501 read as the album";
    for by_release in [false, true] {
        let mut w = sea();
        if by_release {
            w.pairs.push((12, 601, "url"));
        } else {
            w.album_urls.push((1, 60));
        }
        let same = w.row(11, 501, "same", TWO, "");
        let refusal = w.row(12, 601, "different", TWO, "dm:50");
        let done = w.with(&[&same, &refusal]);
        assert_eq!((done.masters(), done.listed()), (vec![(1, 50)], vec![]));
        assert_eq!(
            done.0.crosswalk_mn.refused_url_masters,
            u64::from(!by_release)
        );

        // One vendor is not enough, whatever the names look like, nor is no better entry.
        for by in ["claude-opus", "claude-opus+claude-sonnet"] {
            let row = w.row(12, 601, "different", by, "dm:50");
            let seen = w.with(&[&same, &row]);
            assert_eq!(
                (seen.master(1), seen.listed()),
                (Some(60), vec![better.into(), stays.into()])
            );
        }
        let unnamed = w.row(12, 601, "different", TWO, "");
        assert_eq!(w.with(&[&unnamed]).listed(), [stays]);
        // Nobody read the better entry as the album, or it is another album's by now.
        assert_eq!(w.with(&[&refusal]).listed(), [stays]);
        let mut moved = w.clone();
        moved.mb[0].1 = 2;
        let seen = moved.with(&[&same, &refusal]);
        let again = "dm:50 501 read before";
        assert_eq!(
            (seen.masters(), seen.listed()),
            (vec![(1, 60), (2, 50)], vec![stays.into(), again.into()])
        );

        // If it has another name by now, it is still what the album was read as.
        w.dc[0].1 = 55;
        let seen = w.with(&[&same, &refusal]);
        let asked = vec!["dm:55 501 read before".into()];
        assert_eq!((seen.master(1), seen.listed()), (Some(55), asked));
        // If the wrong entry is merged into it, the album keeps it.
        w.dc[1].1 = 55;
        w.album_urls.retain(|_| by_release);
        let seen = w.with(&[
            &same,
            &w.row(12, 601, "different", TWO, "dm:55")
                .replace("dm:55\td", "dm:60\td"),
        ]);
        assert_eq!(seen.master(1), Some(55));
    }

    // It counts only if the album gets something of it: its credits, or its redirect.
    let mut w = sea();
    let same = w.row(11, 501, "same", TWO, "");
    let refusal = w.row(12, 601, "different", TWO, "dm:50");
    let rows = [&*same, &refusal];
    w.album_urls = vec![(1, 60), (2, 50)];
    w.pairs = vec![(11, 901, "url"), (11, 501, "barcode artist title")];
    assert_eq!(w.with(&rows).masters(), [(1, 50), (2, 50)]);
    w.pairs.pop();
    let seen = w.with(&rows);
    assert_eq!(
        (seen.masters(), seen.listed()),
        (vec![(1, 60), (2, 50)], vec![better.into(), stays.into()])
    );

    // A release that opens another album is no use to one that has a master, unless
    // the album was read as that.
    w.pairs = vec![(21, 901, "url")];
    let lone = [
        &*same,
        &w.row(11, 901, "same", TWO, ""),
        &w.row(12, 601, "different", TWO, "dr:901"),
    ];
    w.album_urls = vec![(1, 60)];
    assert_eq!(w.with(&lone).master(1), Some(50));
    assert_eq!(w.with(&lone[1..]).master(1), None);

    // A link that stays can take the redirect that another refusal counts on.
    w.dc.push((701, 70, "Sea", "Harbour"));
    w.pairs = vec![(21, 601, "barcode artist title")];
    let old = w.row(21, 601, "same", TWO, "");
    let old = old.replace(&print("Sea", "Harbour"), "0");
    let rows = [&*refusal, &old, &w.row(21, 701, "different", TWO, "dm:60")];
    w.album_urls = vec![(2, 50), (2, 70)];
    assert_eq!(w.with(&rows).masters(), [(2, 50)]);
    assert_eq!(w.with(&rows).listed(), ["dm:60 601 read before"]);
    w.album_urls.push((1, 60));
    let seen = w.with(&rows);
    assert_eq!(seen.masters(), [(1, 60), (2, 50)]);
    let put_back = "dm:70 701 refused, but now has a URL";
    assert!(seen.listed().contains(&stays.to_owned()));
    assert!(seen.listed().contains(&put_back.to_owned()));

    // It also goes without a better entry, if the entry was read as another album.
    let mut w = sea();
    w.album_urls = vec![(1, 60)];
    let its_own = w.row(21, 601, "same", TWO, "");
    let refusal = w.row(12, 601, "holds", TWO, "");
    let seen = w.with(&[&its_own, &refusal]);
    assert_eq!((seen.masters(), seen.listed()), (vec![(2, 60)], vec![]));
    let one_vendor = refusal.replace(TWO, "claude-opus+claude-sonnet");
    for rows in [
        [&*its_own, &one_vendor],
        [&its_own.replace("\tsame\t", "\tunclear\t"), &refusal],
        [&w.row(21, 501, "same", TWO, ""), &refusal],
    ] {
        let seen = w.with(&rows);
        assert_eq!(
            (seen.master(1), seen.listed()),
            (Some(60), vec![stays.into()])
        );
    }
    // The two editions are in one album by now, which has both answers. "Same" counts.
    let mut merged = w.clone();
    merged.mb[2].1 = 1;
    assert_eq!(merged.with(&[&its_own, &refusal]).master(1), Some(60));
    // What has to be read again keeps its own link, but says nothing about others.
    let mut edited = w.clone();
    edited.mb[2].3 = "Piston";
    let seen = edited.with(&[&its_own, &refusal]);
    assert_eq!(seen.master(1), Some(60));
    assert_eq!(seen.listed(), [stays, "dm:60 601 read before"]);
    // Unless another pair of the two was read as it is today.
    edited.dc.push((602, 60, "Sea", "Harbour"));
    edited.mb.push((22, 2, "Sea", "Harbour"));
    let other = edited.row(22, 602, "same", TWO, "");
    let seen = edited.with(&[&its_own, &other, &refusal]);
    assert_eq!(seen.masters(), [(2, 60)]);
    assert_eq!(seen.listed(), ["dm:60 601 read before"]);
    // One that moved to the entry was not read there, this month or next.
    let mut moved = sea();
    moved.album_urls = vec![(1, 60)];
    let elsewhere = moved.row(21, 501, "same", TWO, "");
    moved.dc[0].1 = 60;
    let first = moved.with(&[&elsewhere, &refusal]);
    for seen in [&moved.with(&[&first.file()]), &first] {
        assert_eq!(seen.master(1), Some(60));
        assert_eq!(seen.listed(), [stays, "dm:60 501 read before"]);
    }
    // Nor does one that is gone, and the file says so for the merge script.
    let mut gone = w.clone();
    gone.mb.pop();
    let seen = gone.with(&[&its_own, &refusal]);
    assert_eq!(
        (seen.master(1), seen.listed()),
        (Some(60), vec![stays.into()])
    );
    assert!(
        seen.0
            .verdicts
            .file
            .contains("\tsame\tclaude-opus+gpt-astra\t11111111")
    );
    assert!(seen.0.verdicts.file.contains("\t601\t\t\t\n"));

    // One reader refused the code. With URLs, all is as if no one had read it.
    let mut w = sea();
    w.dc.push((602, 60, "Engine", "Wind"));
    let one = w.row(12, 602, "different", "claude-opus", "");
    w.pairs = vec![(12, 602, "barcode"), (11, 601, "barcode")];
    w.album_urls = vec![(1, 50), (1, 60), (2, 60)];
    let (unread, seen) = (w.with(&[]).0, w.with(&[&one]));
    assert_eq!(seen.listed(), ["dm:60 602 refused, but now has a URL"]);
    let seen = seen.0;
    assert_eq!(seen.mb_rg_id_to_dc_master, unread.mb_rg_id_to_dc_master);
    assert_eq!(seen.dc_master_to_rg_gid, unread.dc_master_to_rg_gid);
    assert_eq!(seen.dc_rel_to_mb_rel_id, unread.dc_rel_to_mb_rel_id);
    let report = |l: &SharedLookups| l.refused_code_links.to_tsv();
    assert_eq!(report(&seen), report(&unread));
    // Without them the refusal stands, and is in the report with the rule's own.
    w.album_urls.clear();
    let seen = w.with(&[&one]);
    assert_eq!(seen.masters(), []);
    assert!(report(&seen.0).ends_with("\n11\t601\n12\t602\n"));

    // A changed refusal of a URL says so on its card, and the rule does not hide it.
    let mut w = sea();
    w.pairs.push((12, 601, "url"));
    let row = w.row(12, 601, "different", TWO, "");
    w.dc[1].3 = "Piston";
    // One that nothing links any more is not listed.
    let gone = w.row(11, 501, "different", TWO, "");
    w.mb[0].2 = "Ocean";
    let to_read = w
        .with(&[&row, &gone])
        .0
        .code_links_to_read(&DerivedLinksMap::default());
    assert!(to_read.ends_with("\turl\tread before\n"));
    assert_eq!(to_read.lines().count(), 2);
}

#[test]
fn test_an_old_refusal_stands_while_something_better_is_known() {
    let read_again = |rid: u32| vec![format!("dm:60 {rid} read before")];
    let outcome = |w: &World, rows: &[&str]| {
        let seen = w.with(rows);
        let mut listed = seen.listed();
        listed.retain(|l| !l.ends_with("read as the album"));
        (seen.master(1), listed)
    };
    // Album 1 has a link to 60, but was read as 50. Then 601 is edited, moves or goes.
    let mut w = sea();
    w.dc.push((602, 60, "Sea", "Harbour"));
    let (mut edited, mut moved, mut gone) = (w.clone(), w.clone(), w.clone());
    edited.dc[1].3 = "Harbour (live)/Piston";
    moved.dc[1].1 = 70;
    gone.dc.remove(1);
    let same = w.row(11, 501, "same", TWO, "");
    let its_own = w.row(21, 602, "same", TWO, "");
    let named = w.row(12, 601, "different", TWO, "dm:50");
    let one = w.row(12, 601, "different", "claude-opus", "");
    for (now, card) in [(edited, 601), (moved, 602), (gone, 602)] {
        let mut by_url = now.clone();
        by_url.album_urls = vec![(1, 60)];
        let mut by_code = now;
        by_code.pairs = vec![(12, card, "barcode artist title")];
        for (w, no) in [(&by_url, &named), (&by_code, &one)] {
            // The album keeps what it was read as, this month and next.
            let kept = (Some(50), read_again(card));
            assert_eq!(outcome(w, &[&same, no]), kept);
            assert_eq!(outcome(w, &[&w.with(&[&same, no]).file()]), kept);
            // It has nothing if the entry is surely another album, and else the link.
            assert_eq!(outcome(w, &[&its_own, no]), (None, read_again(card)));
            assert_eq!(outcome(w, &[no]), (Some(60), read_again(card)));
            // Reading the card settles it.
            let again = w.row(12, card, "different", TWO, "dm:50");
            let rows: &[&str] = if card == 601 {
                &[&same, &again]
            } else {
                &[&same, no, &again]
            };
            assert_eq!(outcome(w, rows), (Some(50), vec![]));
        }
        // A link by URL needs what it needed at first.
        assert_eq!(
            outcome(&by_url, &[&same, &one]),
            (Some(60), read_again(card))
        );
    }
    // If the album or the entry itself is merged into another, the refusal goes along.
    let mut entry = w.clone();
    entry.dc.pop();
    entry.dc[1].1 = 70;
    entry.album_urls = vec![(1, 70)];
    let mut album = w.clone();
    (album.mb[0].1, album.mb[1].1) = (3, 3);
    album.album_urls = vec![(3, 60)];
    for (now, rg, card) in [(entry, 1, "dm:70 601"), (album, 3, "dm:60 601")] {
        let seen = now.with(&[&same, &named]);
        assert_eq!(seen.master(rg), Some(50));
        assert!(seen.listed().contains(&format!("{card} read before")));
    }
    // One reader's refusal is as it was read, but the two vendors' is not. It is read.
    let mut both = w.clone();
    both.album_urls = vec![(1, 60)];
    let current = both.row(12, 602, "different", "claude-opus", "dm:50");
    both.dc[1].3 = "Piston";
    let seen = outcome(&both, &[&same, &named, &current]);
    assert_eq!(seen, (Some(50), read_again(602)));
}

#[test]
fn test_what_takes_over_from_a_refused_link_is_read() {
    // Both codes look good, so neither is listed until readers refuse the first.
    let mut w = sea();
    w.pairs = vec![(11, 501, "barcode"), (12, 601, "barcode")];
    assert_eq!(
        (w.with(&[]).master(1), w.with(&[]).listed()),
        (Some(50), vec![])
    );
    let no = w.row(11, 501, "different", TWO, "");
    let took_over = vec!["dm:60 601 took over".to_owned()];
    assert_eq!(
        (w.with(&[&no]).master(1), w.with(&[&no]).listed()),
        (Some(60), took_over)
    );
    // Once it is read, or if the album did not use the refused one, it is not.
    for verdict in ["same", "unclear"] {
        let read = w.row(12, 601, verdict, TWO, "");
        assert_eq!(w.with(&[&no, &read]).listed(), [""; 0]);
    }
    let second = w.row(12, 601, "different", TWO, "");
    assert_eq!(w.with(&[&second]).listed(), [""; 0]);

    // The same for the next album of a release without a master, or of a master's
    // address, and if a URL links them, on two releases or on the album alone.
    let its_own = w.row(12, 501, "same", TWO, "");
    let cases = [
        (
            901,
            "dr:901 901",
            vec![(11, 901, "url"), (21, 901, "url")],
            vec![],
        ),
        (
            601,
            "dm:60 601",
            vec![(11, 601, "url"), (21, 601, "url")],
            vec![],
        ),
        (601, "dm:60 601", vec![], vec![(1, 60), (2, 60)]),
    ];
    for (rid, card, pairs, album_urls) in cases {
        let mut w = sea();
        (w.pairs, w.album_urls) = (pairs, album_urls);
        let no = w.row(11, rid, "different", TWO, "dm:50");
        let seen = w.with(&[&its_own, &no]);
        assert_eq!(seen.master(1), Some(50));
        assert_eq!(seen.listed(), [format!("{card} took over")]);
        let to_read = seen.0.code_links_to_read(&DerivedLinksMap::default());
        assert!(to_read.ends_with("\turl\ttook over\n"));
    }
    // So is a release's own address, if its master is an entry of the next album anyway.
    let mut w = sea();
    w.dc.push((602, 60, "Sea", "Harbour"));
    w.pairs = vec![(11, 601, "url"), (21, 601, "url"), (21, 602, "url")];
    let no = w.row(11, 602, "different", TWO, "dm:50");
    let seen = w.with(&[&its_own, &no]);
    assert_eq!(seen.0.dc_rel_to_mb_rel_id.get(&601), Some(&21));
    assert_eq!(seen.listed(), ["dm:60 601 took over"]);
    // The card says that a URL links the two, even if it is not this pair's.
    w.pairs[1].2 = "barcode artist";
    let seen = w.with(&[&its_own, &no]);
    assert_eq!(seen.0.dc_rel_to_mb_rel_id.get(&601), Some(&21));
    let to_read = seen.0.code_links_to_read(&DerivedLinksMap::default());
    assert!(to_read.ends_with("\turl\ttook over\n"), "{to_read}");
    // And a release without a master that gives credits only now that the master is gone.
    let mut w = sea();
    w.pairs = vec![(11, 901, "url")];
    w.album_urls = vec![(1, 60)];
    assert_eq!(w.with(&[]).listed(), [""; 0]);
    let owned = w.row(21, 601, "same", TWO, "");
    let seen = w.with(&[&owned, &w.row(12, 601, "part", TWO, "")]);
    assert_eq!(
        (seen.master(1), seen.listed()),
        (None, vec!["dr:901 901 took over".into()])
    );
}

#[test]
fn test_links_by_url_are_settled_first() {
    // One vendor refused album 2's URL to 60, so that link stays. Then 50 opens album 1,
    // which was read as 50, and that is what its old refusal of 80 stands on.
    let mut w = sea();
    w.dc = vec![(501, 50, "Sea", "Harbour"), (601, 60, "Sea", "Harbour")];
    w.dc.push((701, 70, "Sea", "Harbour"));
    w.dc.push((801, 80, "Engine", "Wind"));
    w.pairs = vec![(11, 501, "barcode title"), (21, 501, "barcode title")];
    w.pairs.push((11, 801, "barcode title"));
    w.album_urls = vec![(1, 70), (2, 60)];
    let rows = [
        w.row(11, 501, "same", TWO, ""),
        w.row(21, 601, "different", "claude-opus+claude-sonnet", ""),
        w.row(11, 801, "different", TWO, ""),
    ];
    w.dc[3].3 = "Piston";
    let l = w.with(&rows.each_ref().map(String::as_str)).0;
    let opened = l.dc_master_to_rg_gid.get(&50).copied();
    assert_eq!(opened, parse_uuid_bytes(&album_gid(1)).ok());
    assert_eq!(l.verdicts.on(2, "dm:60".into()), Verdict::Open);
    assert_eq!(l.verdicts.on(1, "dm:80".into()), Verdict::Refused);
}

#[test]
fn test_what_only_a_reader_linked_comes_after_the_crosswalk() {
    let gid = |rg: i32| parse_uuid_bytes(&album_gid(rg)).ok();
    // Album 1 has URLs to 50 and 60, and uses 50. The redirect of 60 stays its own.
    let mut w = sea();
    w.album_urls = vec![(1, 50), (1, 60)];
    let l = w.with(&[&w.row(21, 601, "same", TWO, "")]);
    assert_eq!(l.masters(), [(1, 50), (2, 60)]);
    assert_eq!(l.0.dc_master_to_rg_gid.get(&60).copied(), gid(1));

    // A crosswalk release without a master is still where album 1's credits come from.
    let mut w = sea();
    w.pairs.push((11, 901, "url"));
    let same = w.row(11, 501, "same", TWO, "");
    let l = w.with(&[&same]);
    assert_eq!((l.master(1), l.0.dc_rel_to_rg_id(901)), (None, Some(1)));
    assert_eq!(l.0.dc_master_to_rg_gid.get(&50).copied(), gid(1));
    // Unless it is refused itself.
    w.pairs[0].2 = "";
    let l = w.with(&[&same, &w.row(11, 901, "different", TWO, "")]);
    assert_eq!((l.master(1), l.0.dc_rel_to_rg_id(901)), (Some(50), None));

    // Or serves another album, which a URL gave it first.
    w.pairs = vec![(11, 901, "barcode artist"), (21, 901, "url")];
    let l = w.with(&[&same]);
    assert_eq!((l.master(1), l.0.dc_rel_to_rg_id(901)), (Some(50), Some(2)));

    // A code goes first among an album's masters, and among a lone release's albums.
    let mut w = sea();
    w.pairs = vec![(11, 601, "artist barcode"), (21, 901, "artist barcode")];
    let rows = [&*same, &w.row(12, 901, "same", TWO, "")];
    let l = w.with(&rows);
    assert_eq!((l.master(1), l.0.dc_rel_to_rg_id(901)), (Some(60), Some(2)));

    // A master's address opens the album with more pairs of releases, even if it comes
    // later. But first of all one that has its credits from it.
    let mut w = sea();
    w.dc = vec![(601, 60, "Sea", "Harbour"), (602, 60, "Sea", "Harbour")];
    let by = "barcode title";
    w.pairs = vec![(11, 601, by), (21, 601, by), (21, 602, by)];
    let l = w.with(&[]);
    assert_eq!(l.masters(), [(1, 60), (2, 60)]);
    assert_eq!(l.0.dc_master_to_rg_gid.get(&60).copied(), gid(2));
    w.album_urls = vec![(2, 50)];
    let l = w.with(&[]);
    assert_eq!(l.masters(), [(1, 60), (2, 50)]);
    assert_eq!(l.0.dc_master_to_rg_gid.get(&60).copied(), gid(1));

    // A "same" is about the master. One of its releases opens the album that needs no
    // reader for it, whichever comes first.
    let mut w = sea();
    w.mb[2] = (21, 2, "Engine", "Wind");
    w.dc = vec![(601, 60, "Engine", "Wind")];
    w.pairs = vec![(11, 601, "barcode"), (21, 601, "barcode")];
    let l = w.with(&[&w.row(11, 601, "same", TWO, "")]);
    assert_eq!(l.masters(), [(1, 60), (2, 60)]);
    assert_eq!(l.0.dc_rel_to_rg_id(601), Some(2));
    // Without a master it is about the release itself, and the first one keeps it.
    w.dc[0].1 = 0;
    let l = w.with(&[&w.row(11, 601, "same", TWO, "")]);
    assert_eq!(l.0.dc_rel_to_rg_id(601), Some(1));
}

#[test]
fn test_same_wins_and_is_read_again_when_records_move() {
    // One album, and the releases that share a barcode with it.
    let engine = |dc: &[(u32, u32, &'static str)]| World {
        mb: vec![(11, 1, "Sea", "Harbour/Piston")],
        dc: dc
            .iter()
            .map(|&(rid, mid, t)| (rid, mid, "Engine", t))
            .collect(),
        pairs: dc.iter().map(|d| (11, d.0, "barcode")).collect(),
        ..World::default()
    };
    let read = |world: &World, rid: u32, verdict: &str| world.row(11, rid, verdict, TWO, "");
    let outcome = |world: &World, rows: &[&str]| {
        let seen = world.with(rows);
        (seen.master(1), seen.listed())
    };
    let again = |entry: &str| vec![format!("{entry} read before")];

    // Master 40 is merged into 50, which has a refusal of its own.
    let was = engine(&[(501, 50, "A/B"), (502, 40, "C/D")]);
    let (no, yes) = (read(&was, 501, "different"), read(&was, 502, "same"));
    let mut now = engine(&[(501, 50, "A/B"), (502, 50, "C/D")]);
    for _ in 0..2 {
        assert_eq!(outcome(&now, &[&yes, &no]), (Some(50), again("dm:50 502")));
        assert_eq!(outcome(&now, &[&no, &yes]), (Some(50), again("dm:50 502")));
        // The same once the two share no code any more, and next month.
        let next = now.with(&[&no, &yes]).file();
        assert_eq!(outcome(&now, &[&next]), (Some(50), again("dm:50 502")));
        now.pairs.pop();
    }
    let settled = read(&now, 502, "same");
    assert_eq!(outcome(&now, &[&settled, &no]), (Some(50), vec![]));

    // Of two that were read as the same, the one that changes is read.
    let both = [&*settled, &read(&now, 501, "same")];
    assert_eq!(outcome(&now, &both), (Some(50), vec![]));
    let edited = engine(&[(501, 50, "A/B"), (502, 50, "C/E")]);
    for rows in [both, [both[1], both[0]]] {
        assert_eq!(outcome(&edited, &rows), (Some(50), again("dm:50 502")));
    }
    // If both do, both are to be read, one after the other.
    let edited = engine(&[(501, 50, "A/F"), (502, 50, "C/E")]);
    let file = edited.with(&both).file();
    let marked = |l: &&str| l.matches("\t?").count() == 2;
    assert_eq!(file.lines().filter(marked).count(), 2);
    // The mark does not pile up, and the next edit shows below it.
    assert_eq!(edited.with(&[&file]).file(), file);
    let later = engine(&[(501, 50, "A/F"), (502, 50, "C/G")]);
    let next = later.with(&[&file]).file();
    assert!(next.contains(&print("Engine", "C/G")) && !next.contains(&print("Engine", "C/E")));

    // 502 moves on, and the release left behind is refused. 502 keeps its link.
    let left = engine(&[(501, 40, "A/B"), (502, 50, "C/D")]);
    let rows = [&*yes, &read(&left, 501, "different")];
    assert_eq!(outcome(&left, &rows), (Some(50), again("dm:50 502")));

    // 501 and 502 looked the same when 502 was read. Then 502 is put right. Whatever was
    // read is read again, though the rule itself would keep the link now.
    let twins = engine(&[(501, 50, "A/B"), (502, 50, "A/B")]);
    let right = engine(&[(501, 50, "A/B"), (502, 50, "Harbour/Piston")]);
    let (no, yes) = (read(&twins, 502, "different"), read(&twins, 502, "same"));
    assert_eq!(outcome(&twins, &[&no]), (None, vec![]));
    assert_eq!(outcome(&right, &[&no]), (Some(50), again("dm:50 502")));
    assert_eq!(outcome(&twins, &[&yes]), (Some(50), vec![]));
    assert_eq!(outcome(&right, &[&yes]), (Some(50), again("dm:50 502")));

    // A lone release is listed even where the album has a master and does not use it.
    let lone = engine(&[(903, 0, "A/B")]);
    let yes = read(&lone, 903, "same");
    let edited = engine(&[(903, 0, "A/C"), (504, 60, "Harbour/Piston")]);
    assert_eq!(outcome(&edited, &[&yes]), (Some(60), again("dr:903 903")));
}

#[test]
fn test_a_release_that_is_gone_has_a_stand_in_until_that_is_read() {
    let mut was = sea();
    was.dc.push((502, 50, "Sea", "Piston"));
    was.mb.push((13, 1, "Sea", "Piston"));
    let same = was.row(13, 502, "same", TWO, "");
    let no = was.row(13, 601, "different", TWO, "");

    // 11 and 501 stand in for 13 and 502. Nothing does for a refusal.
    let w = sea();
    let seen = w.with(&[&same, &no]);
    assert_eq!(
        (seen.masters(), seen.listed()),
        (vec![(1, 50)], vec!["dm:50 501 read before".into()])
    );
    // The file has them under their own names, and unread, so a reading replaces the row.
    let file = seen.file();
    let head = format!(
        "{}\tdm:50\tsame\t{TWO}\t{}\t501\t?{print}\t?{print}\t\n",
        album_gid(1),
        release_gid(11),
        print = print("Sea", "Harbour")
    );
    assert!(file.starts_with(&head), "{file}");
    assert_eq!(w.with(&[&file]).listed(), ["dm:50 501 read before"]);
    let settled = file.replace(&head, &w.row(11, 501, "same", TWO, ""));
    let seen = w.with(&[&settled]);
    assert_eq!((seen.masters(), seen.listed()), (vec![(1, 50)], vec![]));
    let refused = file.replace(&head, &w.row(11, 501, "different", TWO, ""));
    let seen = w.with(&[&refused]);
    assert_eq!((seen.masters(), seen.listed()), (vec![], vec![]));

    // A stand-in that was read itself needs no other row, and wins as a "same" does.
    let own = w.row(11, 501, "same", "claude-opus", "");
    assert_eq!(w.with(&[&same, &own]).file(), own);
    let own = w.row(11, 501, "related", TWO, "");
    assert_eq!(w.with(&[&own, &same]).file(), head);
    // It is listed once, even if that verdict has lapsed and a URL protects the link.
    let mut w = w.clone();
    let own = own.replace(&print("Sea", "Harbour"), "0");
    w.album_urls.push((1, 50));
    assert_eq!(w.with(&[&own, &same]).listed(), ["dm:50 501 read before"]);
}

#[test]
fn test_a_same_is_followed_from_month_to_month_or_reported() {
    let mut w = sea();
    let same = w.row(11, 501, "same", TWO, "");
    // Master 50 is merged into 60. The month after, release 501 is merged into 601.
    w.dc[0].1 = 60;
    let moved = w.with(&[&same]);
    assert_eq!(moved.masters(), [(1, 60)]);
    assert_eq!(moved.listed(), ["dm:60 501 read before"]);
    w.dc.remove(0);
    let next = w.with(&[&moved.file()]);
    assert_eq!(
        (next.masters(), next.listed()),
        (vec![(1, 60)], vec!["dm:60 601 read before".into()])
    );
    // Without the file of the month between, nothing says where it went. It is reported.
    let lost = w.with(&[&same]);
    let unsure = same.replace(&print("Sea", "Harbour"), "");
    assert_eq!((lost.masters(), lost.file()), (vec![], unsure));
    let report = format!("{}\tSea\t\n", same.trim_end_matches('\n'));
    assert!(lost.0.verdicts.unplaced.ends_with(&report));
    assert_eq!(next.0.verdicts.unplaced.lines().count(), 1);
    // So is a refusal, if it was one that could undo a link by URL.
    let reported = |by: &str| {
        let no = same.replace("same", "part").replace(TWO, by);
        w.with(&[&no]).0.verdicts.unplaced.lines().count() - 1
    };
    assert_eq!((reported(TWO), reported("claude-opus")), (1, 0));
}

#[test]
fn test_code_links_command_leaves_other_files_alone() {
    let tmp = tempfile::tempdir().ok();
    assert!(tmp.is_some());
    let Some(tmp) = tmp else { return };
    let keep = tmp.path().join("derived_links/keep.txt");
    assert!(fs::create_dir_all(tmp.path().join("derived_links")).is_ok());
    assert!(fs::write(&keep, "mine").is_ok());
    let empty_mirror = write_mock_psql(tmp.path(), &[]);
    let done = run_code_links(&empty_mirror.to_string_lossy(), None, tmp.path());
    assert!(done.is_ok(), "{done:?}");
    assert!(keep.exists());
    let files = fs::read_dir(tmp.path()).map(|d| d.count()).ok();
    // The folder, the mock and its rules, the three lists and the two files of verdicts.
    assert_eq!(files, Some(8));
    // It does not write over what it reads.
    let own = tmp.path().join("verdicts.tsv");
    let done = run_code_links(&empty_mirror.to_string_lossy(), Some(&own), tmp.path());
    assert!(done.is_err());
}

/// Discogs has the remix, album 2, as releases 502 and 503 of the original, album 1.
fn remix() -> World {
    World {
        mb: vec![(11, 1, "Sea", "Sea/Tide"), (21, 2, "Sea", "Sea (Fog Mix)")],
        dc: vec![
            (501, 50, "Sea", "Sea/Tide"),
            (502, 50, "Sea", "Sea (Fog Mix)"),
            (503, 50, "Sea", "Sea (Fog Mix)"),
            (601, 60, "Wind", "Wind"),
        ],
        // Someone put the remix on the original, too.
        pairs: vec![
            (11, 502, "url"),
            (11, 501, "barcode title"),
            (21, 502, "url"),
        ],
        ..World::default()
    }
}

/// The same row, about its release and not the master.
fn by_itself(row: &str) -> String {
    let mut cols: Vec<&str> = row.split('\t').collect();
    let own = format!("dr:{}", cols[5]);
    cols[1] = &own;
    cols.join("\t")
}

const NOTHING: [&str; 0] = [];

#[test]
fn test_one_edition_of_an_entry_can_be_an_album() {
    let gid = |rg: i32| parse_uuid_bytes(&album_gid(rg)).ok();
    let mut w = remix();
    let edition = w.row(21, 502, "edition", TWO, "");
    assert_eq!(w.with(&[]).masters(), [(1, 50), (2, 50)]);
    let seen = w.with(&[&edition]);
    let l = &seen.0;
    // The remix has 502 for itself, and the original the whole entry, as before.
    assert_eq!(seen.masters(), [(1, 50)]);
    assert_eq!(seen.listed(), NOTHING);
    assert_eq!(l.lone_rel_rg_ids, HashMap::from([(502, vec![2])]));
    assert_eq!(
        (l.dc_rel_to_rg_id(502), l.dc_rel_to_rg_id(501)),
        (Some(2), Some(1))
    );
    assert_eq!(l.dc_master_to_rg_gid.get(&50).copied(), gid(1));
    assert_eq!(l.mb_rel_id_to_dc_rel.get(&21), Some(&502));
    assert_eq!(seen.file(), edition);

    // It can have more than one, and needs no link of its own.
    w.pairs.pop();
    let two = w.with(&[&edition, &w.row(21, 503, "edition", TWO, "")]);
    let both = HashMap::from([(502, vec![2]), (503, vec![2])]);
    assert_eq!(
        (two.masters(), &two.0.lone_rel_rg_ids),
        (vec![(1, 50)], &both)
    );
    assert_eq!(
        (two.0.dc_rel_to_rg_id(502), two.0.dc_rel_to_rg_id(503)),
        (Some(2), Some(2))
    );
    // A code will do, even if no name agrees.
    w.mb.push((22, 2, "Meer", "Nebel"));
    w.pairs.push((22, 502, "barcode"));
    let seen = w.with(&[&edition]);
    assert_eq!(seen.0.mb_rel_id_to_dc_rel.get(&22), Some(&502));
    assert_eq!(seen.listed(), NOTHING);

    // Two albums can be one edition. Its address opens one of them. A third that has no
    // reader keeps what it had, though only that edition ties it to the entry.
    let mut w = remix();
    w.mb.push((31, 3, "Sea", "Sea (Fog Mix)"));
    w.pairs.push((31, 502, "url"));
    let seen = w.with(&[&edition]);
    assert_eq!(seen.masters(), [(1, 50), (3, 50)]);
    assert_eq!(seen.listed(), NOTHING);
    let seen = w.with(&[&edition, &w.row(31, 502, "edition", TWO, "")]);
    assert_eq!(seen.0.lone_rel_rg_ids, HashMap::from([(502, vec![2, 3])]));
    assert_eq!(
        (seen.masters(), seen.0.dc_rel_to_rg_id(502)),
        (vec![(1, 50)], Some(2))
    );

    // No other entry takes over from it, or adds to it, unless it was read.
    w.album_urls = vec![(2, 60), (2, 50)];
    w.dc.push((701, 0, "Fog", "Fog"));
    w.pairs
        .extend([(21, 701, "url"), (31, 701, "barcode artist")]);
    let seen = w.with(&[&edition]);
    assert_eq!(seen.master(2), None);
    assert_eq!(seen.listed(), NOTHING);
    assert_eq!(seen.0.lone_rel_rg_ids, HashMap::from([(502, vec![2])]));
    assert_eq!(seen.0.dc_rel_to_rg_id(701), Some(2));
    let seen = w.with(&[&edition, &w.row(21, 701, "same", TWO, "")]);
    assert_eq!(
        seen.0.lone_rel_rg_ids,
        HashMap::from([(502, vec![2]), (701, vec![2])])
    );
    // If the album was read as the whole of this entry, too, it has that.
    let seen = w.with(&[&edition, &w.row(21, 503, "same", TWO, "")]);
    assert_eq!(
        (seen.master(2), seen.0.lone_rel_rg_ids.get(&502)),
        (Some(50), None)
    );

    // It says nothing about whose the rest is. So it does not take the entry from an
    // album that has it by URL and nothing better, whoever refused that.
    let mut w = remix();
    w.mb.push((41, 4, "Gale", "Storm"));
    w.album_urls = vec![(4, 50)];
    let seen = w.with(&[&w.row(41, 501, "different", TWO, ""), &edition]);
    assert_eq!(seen.master(4), Some(50));
    assert_eq!(seen.listed(), ["dm:50 501 refused, but now has a URL"]);

    for broken in [
        // One vendor can't refuse a link by URL.
        edition.replace(TWO, "claude-opus+claude-sonnet"),
        edition.replace("\t\n", "\tdm:60\n"),
        edition.replace("dr:502", "dm:50"),
    ] {
        assert!(CodeLinkVerdicts::parse(&format!("{VERDICT_HEADER}{broken}")).is_err());
    }
}

#[test]
fn test_every_release_paired_with_a_split_entry_is_read_by_itself() {
    let mut w = remix();
    let edition = w.row(21, 502, "edition", TWO, "");
    // One that the crosswalk adds, even if the rule would refuse it.
    w.dc.push((504, 50, "Gale", "Storm/Hail"));
    for (by, shares) in [("url", "url"), ("barcode", "")] {
        w.pairs.push((21, 504, by));
        let seen = w.with(&[&edition]);
        assert_eq!(seen.listed(), ["dr:504 504 new edition"]);
        let list = seen.0.code_links_to_read(&DerivedLinksMap::default());
        assert!(list.ends_with(&format!("\t{shares}\tnew edition\n")));
        w.pairs.pop();
    }
    w.pairs.push((21, 504, "url"));
    let no = by_itself(&w.row(21, 504, "related", TWO, ""));
    let seen = w.with(&[&edition, &no]);
    assert_eq!(seen.listed(), NOTHING);
    assert_eq!(seen.0.dc_rel_to_rg_id(504), None);
    assert_eq!(seen.file(), [&*edition, &no].concat());
    // It is read again when it changes, this month and the next, beside what the album has.
    w.dc[4].3 = "Sea (Fog Mix)";
    let seen = w.with(&[&edition, &no]);
    for s in [w.with(&[&seen.file()]), seen] {
        let again = ["dr:502 502 read as the album", "dr:504 504 read before"];
        assert_eq!(s.listed(), again);
        assert_eq!(s.0.lone_rel_rg_ids, HashMap::from([(502, vec![2])]));
    }

    // So it is if no one could tell what it is.
    let unclear = no.replace("related", "unclear");
    let again = ["dr:502 502 read as the album", "dr:504 504 read before"];
    assert_eq!(w.with(&[&edition, &unclear]).listed(), again);
    w.pairs[3].2 = "barcode";
    let seen = w.with(&[&edition, &unclear]);
    assert_eq!(seen.listed(), ["dr:504 504 new edition"]);
    let unclear = by_itself(&w.row(21, 504, "unclear", TWO, ""));
    assert_eq!(w.with(&[&edition, &unclear]).listed(), NOTHING);

    // The answer was never about the master. Without the edition it does not hold.
    w.dc.remove(1);
    w.pairs = vec![(21, 504, "url"), (21, 503, "url")];
    assert_eq!(w.with(&[&edition, &no]).master(2), Some(50));

    // A release that was read as the album before Discogs put it there is an edition, too.
    let mut then = remix();
    then.dc[2].1 = 0;
    let same = then.row(21, 503, "same", TWO, "");
    let seen = remix().with(&[&edition, &same]);
    assert_eq!(
        (seen.master(2), seen.0.dc_rel_to_rg_id(503)),
        (None, Some(2))
    );
    assert_eq!(seen.listed(), NOTHING);
    assert!(seen.0.verdicts.is_edition(2, 503));
    // By itself it is not one, and the whole entry is read.
    let seen = remix().with(&[&same, &remix().row(21, 501, "holds", TWO, "")]);
    assert_eq!(seen.master(2), Some(50));
    assert_eq!(seen.listed(), ["dm:50 503 read before"]);
}

#[test]
fn test_an_entry_is_split_by_hand_and_read() {
    let mut w = remix();
    w.pairs.push((21, 503, "url"));
    // A row by hand has no fingerprints, so the release is read, with the other one.
    let edition = w.row(21, 502, "edition", TWO, "");
    let of_two = print("Sea", "Sea (Fog Mix)");
    let seen = w.with(&[&edition.replace(&of_two, "?")]);
    let new = ["dr:502 502 read before", "dr:503 503 new edition"];
    assert_eq!(seen.listed(), new);

    // The list goes on cards, and the answers in the file.
    let Ok(tmp) = tempfile::tempdir() else {
        unreachable!("no folder");
    };
    let file = |name: &str| tmp.path().join(name);
    let list = seen.0.code_links_to_read(&DerivedLinksMap::default());
    let numbers = ["answer", "1A", "1B"].iter().zip(list.lines());
    let key: String = numbers.map(|(n, line)| format!("{n}\t{line}\n")).collect();
    let answers = "1A\tsame\tx\tsure\n1B\trelated\tx\tsure\n";
    for (name, text) in [
        ("verdicts.tsv", &*seen.0.verdicts.file),
        ("read1/cards/key.tsv", &key),
        ("read1/claude-opus/001.tsv", answers),
        ("read1/gemini-neon/001.tsv", answers),
    ] {
        let folder = file(name).parent().map(fs::create_dir_all);
        assert!(folder.is_some_and(|made| made.is_ok()));
        assert!(fs::write(file(name), text).is_ok());
    }
    let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../curation/code-links");
    let merge = std::process::Command::new("python3")
        .arg(scripts.join("merge_answers.py"))
        .arg(file("read1"))
        .args([Path::new("--verdicts"), &file("verdicts.tsv")])
        .args([Path::new("--disagree"), &file("disagree.tsv")])
        .args([Path::new("--doubtful"), &file("doubtful.tsv")])
        .output();
    assert!(
        merge.as_ref().is_ok_and(|m| m.status.success()),
        "{merge:?}"
    );

    let merged = fs::read_to_string(file("verdicts.tsv")).unwrap_or_default();
    let rows = merged.strip_prefix(VERDICT_HEADER).unwrap_or_default();
    let seen = w.with(&[rows]);
    assert_eq!(seen.listed(), NOTHING);
    assert_eq!(seen.0.lone_rel_rg_ids, HashMap::from([(502, vec![2])]));
    assert_eq!(
        (seen.0.dc_rel_to_rg_id(502), seen.0.dc_rel_to_rg_id(503)),
        (Some(2), None)
    );
    assert!(rows.contains("\tdr:502\tedition\tclaude-opus+gemini-neon\t"));
    assert_eq!(seen.file(), rows);
}

#[test]
fn test_an_edition_stays_an_album_when_records_change() {
    let was = remix();
    let edition = was.row(21, 502, "edition", TWO, "");
    let same = was.row(21, 502, "same", TWO, "");
    // What is to be read, this month and the next, with the file brought up to date.
    let after = |rows: &[&str], change: &dyn Fn(&mut World)| {
        let mut w = was.clone();
        change(&mut w);
        let seen = w.with(rows);
        let next = w.with(&[&seen.file()]);
        for s in [&seen, &next] {
            assert_eq!(s.masters(), [(1, 50)]);
            assert_eq!(s.0.lone_rel_rg_ids[&502][0], 2);
            assert_eq!(s.0.dc_rel_to_rg_id(502), Some(2));
        }
        assert_eq!((seen.file(), seen.listed()), (next.file(), next.listed()));
        seen.listed()
    };
    let rows = [&*edition];
    // The rest of the entry can change, or go.
    assert_eq!(after(&rows, &|w| w.dc[0].3 = "Sea/Foam"), NOTHING);
    let gone = after(&rows, &|w| {
        w.dc.remove(0);
        w.pairs.remove(1);
    });
    assert_eq!(gone, NOTHING);
    // Discogs can give it another master, or none, whatever else has its URL.
    assert_eq!(after(&rows, &|w| w.dc[1].1 = 60), NOTHING);
    assert_eq!(after(&rows, &|w| w.dc[1].1 = 0), NOTHING);
    // If one of the two changes, or another release of the album stands in, it is read.
    let again = ["dr:502 502 read before"];
    assert_eq!(after(&rows, &|w| w.dc[1].3 = "Sea (Fog Mix)/Foam"), again);
    let new_release = |w: &mut World| {
        w.mb[1].0 = 20;
        w.pairs[2].0 = 20;
    };
    assert_eq!(after(&rows, &new_release), again);
    // An album that was read as the whole entry is merged into this one, on that release.
    let other = same.replace(&album_gid(2), &album_gid(3));
    let other = other.replace(&release_gid(21), &release_gid(20));
    assert_eq!(after(&[&edition, &other], &new_release), again);

    // Without a master it is one release among others. Another album has it, too, if the
    // crosswalk gives it to that one first, and only then.
    let mut w = was.clone();
    w.dc[1].1 = 0;
    w.mb.push((31, 3, "Sea", "Sea (Fog Mix)"));
    let (first, second) = ("url", "barcode artist");
    for (ours, theirs, albums) in [(second, first, vec![2, 3]), (first, second, vec![2])] {
        w.pairs = vec![(21, 502, ours), (31, 502, theirs)];
        let seen = w.with(&[&edition]);
        assert_eq!(seen.0.lone_rel_rg_ids, HashMap::from([(502, albums)]));
        assert_eq!(seen.0.dc_rel_to_rg_id(502), Some(2));
    }

    // Without the release there is no edition. That is reported, every month.
    let mut w = was.clone();
    w.dc.remove(1);
    w.album_urls.push((2, 50));
    let seen = w.with(&[&edition]);
    let next = w.with(&[&seen.file()]);
    for s in [seen, next] {
        assert_eq!(s.masters(), [(1, 50), (2, 50)]);
        assert_eq!(s.0.verdicts.unplaced.lines().count(), 2);
    }
}

#[test]
fn test_a_verdict_keeps_the_derived_linker_off_a_pair() {
    let tmp = tempfile::tempdir().ok();
    assert!(tmp.is_some());
    let Some(tmp) = tmp else { return };
    const SONGS: &str = "Low Tide/Breakwater/Night Ferry/Lamp Room";
    let w = World {
        mb: vec![(11, 1, "Harbour Songs", SONGS)],
        dc: vec![(501, 50, "Harbour Songs", SONGS)],
        ..World::default()
    };
    let (mut mb_tracks, mut dc_tracks) = (String::new(), String::new());
    for (n, song) in SONGS.split('/').enumerate() {
        mb_tracks += &format!("11\t1\t{n}\t{song}\t20{n}000\n");
        dc_tracks += &format!("501\t{n}\t{n}\t{song}\t20{n}\n");
    }
    let linker = write_mock_psql(
        tmp.path(),
        &[
            (
                "FROM mb.release_group rg",
                &format!("1\t{}\tThe Tugs\tHarbour Songs\t11\n", album_gid(1)),
            ),
            ("FROM mb.track t", &mb_tracks),
            (
                "FROM discogs.master m",
                "50\t501\t{\"The Tugs\"}\tHarbour Songs\n",
            ),
            ("FROM discogs.release r", "501\t50\n"),
            ("FROM discogs.release_track", &dc_tracks),
        ],
    );
    let pg = PgClient::new(linker.to_string_lossy().as_ref());
    let derived = |rows: &[&str]| {
        let none = LinkOverrides::default();
        let links = compute_derived_links(&pg, &w.with(rows).0, &none, "", tmp.path()).ok()?;
        Some((links.mb_to_link.len(), links.summary.rejected_by_reader))
    };
    assert_eq!(derived(&[]), Some((1, 0)));
    let row = w.row(11, 501, "related", "claude-opus", "");
    assert_eq!(derived(&[&row]), Some((0, 1)));
}

/// A Discogs release from `(position, title, seconds)` and `(place, name, role)`.
fn dc_release(
    tracks: &[(&str, &str, u32)],
    credits: &[(&str, &str, &str)],
) -> ParsedDiscogsRelease {
    ParsedDiscogsRelease {
        release_id: 700,
        artist_ids: vec![9],
        tracks: (1..)
            .zip(tracks)
            .map(|(seq, &(position, title, secs))| ParsedDiscogsTrack {
                seq,
                position: position.to_owned(),
                title: title.to_owned(),
                duration_ms: (secs > 0).then_some(secs * 1_000),
            })
            .collect(),
        credits: credits
            .iter()
            .map(|&(place, name, role)| ParsedDiscogsCredit {
                track_pos: place.to_owned(),
                artist_id: None,
                artist_name: name.to_owned(),
                credited_as: String::new(),
                role: role.to_owned(),
            })
            .collect(),
        ..ParsedDiscogsRelease::default()
    }
}

/// An album with these track lists, called "Harbour Songs", and with `about` said of it.
fn set_album(about: &str, lists: &[&[(&str, u32)]]) -> SetAlbum {
    let tracks = |list: &&[(&str, u32)]| -> Vec<Track> {
        let track = |&(title, secs): &(&str, u32)| Track::new(title, secs * 1_000);
        list.iter().map(track).collect()
    };
    SetAlbum {
        key: "m:album".to_owned(),
        title: "Harbour Songs".to_owned(),
        about: about.to_owned(),
        lists: lists.iter().map(tracks).collect(),
    }
}

/// The album's tracks that each credit of `rel` lands on, or `None` if the album is
/// not found in it.
fn placed(
    lists: &[&[(&str, u32)]],
    is_volume: bool,
    rel: &ParsedDiscogsRelease,
) -> Option<Vec<(String, String, String)>> {
    placed_as("", lists, is_volume, rel)
}

fn placed_as(
    about: &str,
    lists: &[&[(&str, u32)]],
    is_volume: bool,
    rel: &ParsedDiscogsRelease,
) -> Option<Vec<(String, String, String)>> {
    let album = set_album(about, lists);
    let edition = SetLink { album, is_volume }.edition(rel)?;
    // The set's artists are not the album's.
    assert!(edition.artist_ids.is_empty());
    let row =
        |c: &ParsedDiscogsCredit| (c.artist_name.clone(), c.role.clone(), c.track_pos.clone());
    Some(edition.credits.iter().map(row).collect())
}

fn rows(expected: &[(&str, &str, &str)]) -> Option<Vec<(String, String, String)>> {
    let row = |&(a, b, c): &(&str, &str, &str)| (a.to_owned(), b.to_owned(), c.to_owned());
    Some(expected.iter().map(row).collect())
}

#[test]
fn test_set_gives_an_album_only_the_credits_on_its_tracks() {
    // Two records in one box, each with a "Mole", and a heading over each.
    let set = [
        ("", "Engine Room", 0),
        ("1-1", "Piston", 200),
        ("1-2", "Mole", 150),
        ("1-3", "Cam", 220),
        ("", "Harbour Songs", 0),
        ("2-1", "Harbour", 180),
        ("2-2", "Mole", 240),
        ("2-3", "Low Tide", 300),
    ];
    let album: &[(&str, u32)] = &[("Harbour", 181), ("Mole", 240), ("Low Tide", 300)];
    let credits = [
        ("", "Whole Box", "Producer"),
        ("1-2", "Other Mole", "Producer"),
        ("1-1 to 1-3", "Other Disc", "Producer"),
        ("2-2", "Mole Player", "Bass"),
        ("1-3 to 2-1", "Both Discs", "Mixed By"),
        ("2", "Disc Or Track", "Recorded By"),
        ("1, 2", "Discs Or Tracks", "Recorded By"),
        ("1 to 3", "A Range Of Either", "Recorded By"),
        ("1-7", "Another Range", "Recorded By"),
        ("2-1 to 2-3", "Second Disc", "Recorded By"),
        ("CD 2", "Named Disc", "Mixed By"),
        ("Disc 1, CD 2", "Both Named", "Mixed By"),
        ("CD 3", "No Such Disc", "Mixed By"),
        ("#5", "Under Heading", "Artwork By"),
        ("#1", "Other Heading", "Artwork By"),
        ("Side Z", "Nowhere", "Producer"),
    ];
    let expected = rows(&[
        ("Mole Player", "Bass", "#2"),
        ("Both Discs", "Mixed By", "#1"),
        ("Second Disc", "Recorded By", "#1,#2,#3"),
        ("Named Disc", "Mixed By", "#1,#2,#3"),
        ("Both Named", "Mixed By", "#1,#2,#3"),
    ]);
    assert_eq!(
        placed(&[album], false, &dc_release(&set, &credits)),
        expected
    );

    // A place counts only if each piece of it is a position that one line has.
    let find = |set: &[(&str, &str, u32)], place: &str| {
        let on = placed(
            &[album],
            false,
            &dc_release(set, &[(place, "Diver", "Bass")]),
        );
        on.map(|credits| credits.into_iter().map(|c| c.2).collect::<String>())
    };
    let long = [
        ("1-10", "Harbour", 180),
        ("1-11", "Mole", 240),
        ("1-12", "Low Tide", 300),
        ("2-1", "Cam", 220),
    ];
    for (place, on) in [
        ("1-10, 1-12", "#1,#3"),
        ("1-10 to 1-11", "#1,#2"),
        ("1-11 - 2-1", "#2,#3"),
        ("1-11-1-12", "#2,#3"),
        ("1-1", ""),
        ("1\u{a0}to\u{a0}2", ""),
        ("1-10, 1", ""),
        ("1-10 to 1-20", ""),
    ] {
        assert_eq!(find(&long, place).as_deref(), Some(on), "{place}");
    }
    // Where each disc starts again at 1, "2" does not say which disc, but "3" does. A
    // number after "#" is a line without a position, whatever a position looks like.
    let again = [
        ("1", "Harbour", 180),
        ("2", "Mole", 240),
        ("3", "Low Tide", 300),
        ("1", "Piston", 200),
        ("2", "Cam", 210),
    ];
    let numbered = [
        ("#2", "Piston", 200),
        ("#3", "Harbour", 180),
        ("#4", "Mole", 240),
        ("#5", "Low Tide", 300),
    ];
    assert_eq!(find(&again, "3").as_deref(), Some("#3"));
    let mut medley = vec![
        ("1", "Harbour", 180),
        ("2", "Mole", 240),
        ("3", "Low Tide", 300),
        ("1, 2", "Harbour / Mole", 420),
    ];
    assert_eq!(find(&medley, "1, 2").as_deref(), Some(""));
    // A position that two lines have is neither of them, and nothing else either.
    medley.push(("1, 2", "Mole / Harbour", 420));
    assert_eq!(find(&medley, "1, 2").as_deref(), Some(""));
    let twice = [
        ("1-2", "Piston", 200),
        ("1-2", "Cam", 210),
        ("1", "Harbour", 180),
        ("2", "Mole", 240),
        ("3", "Low Tide", 300),
    ];
    for (place, on) in [("1-2", ""), ("1-2, 3", ""), ("1-3", "#1,#2,#3")] {
        assert_eq!(find(&twice, place).as_deref(), Some(on), "{place}");
    }
    for (set, place) in [
        (&again[..], "2"),
        (&again, "#1, 3"),
        (&numbered, "#2"),
        (&numbered, "#3"),
    ] {
        assert_eq!(find(set, place).as_deref(), Some(""), "{place}");
    }

    // The list that fits best is taken: here not the one with a bonus track.
    let bonus = [&[("Rope", 90)], album].concat();
    let found = placed(&[&bonus, album], false, &dc_release(&set, &credits));
    assert_eq!(found, expected);
}

#[test]
fn test_set_album_is_found_by_titles_and_lengths_in_one_place() {
    let credits = [("4", "Diver", "Bass")];
    let find = |album: &[(&str, u32)], set: &[(&str, &str, u32)]| {
        placed(&[album], false, &dc_release(set, &credits))
    };
    let album = [("Dawn", 400), ("Noon", 600), ("Dusk", 500)];
    let front = [("1", "Piston", 200), ("2", "Cam", 210)];
    let with = |rest: &[(&'static str, &'static str, u32)]| [&front[..], rest].concat();

    // Other titles, but the lengths fit, one after the other.
    let titled = with(&[("3", "I", 401), ("4", "II", 598), ("5", "III", 500)]);
    assert_eq!(find(&album, &titled), rows(&[("Diver", "Bass", "#2")]));
    // Either side of "A = B" is the title.
    let two = with(&[
        ("3", "Aube = Dawn", 0),
        ("4", "Midi = Noon", 0),
        ("5", "Soir = Dusk", 0),
    ]);
    assert_eq!(find(&album, &two), rows(&[("Diver", "Bass", "#2")]));
    // A title whose length is far off is another version.
    let live = with(&[("3", "Dawn", 400), ("4", "Noon", 900), ("5", "Dusk", 500)]);
    assert_eq!(find(&album, &live), rows(&[]));

    // Where the lengths have slipped by a track, the titles say which is which.
    let mix = [("Dawn", 300), ("Noon", 400), ("Dusk", 600), ("Rope", 500)];
    let slipped = [("3", "Dawn", 400), ("4", "Noon", 600), ("5", "Dusk", 500)];
    assert_eq!(find(&mix, &with(&slipped)), None);

    // One length by itself is chance.
    let single = [("Rope", 600)];
    assert_eq!(find(&single, &titled), None);
    // One track of three is not the album.
    let one = with(&[("3", "Dawn", 0), ("4", "Belt", 0), ("5", "Rope", 0)]);
    assert_eq!(find(&album, &one), None);
    // Found twice, once for each mix, it could be either.
    let once = [("Dawn", 400), ("Noon", 600), ("Dusk", 500)];
    let twice: Vec<(String, &str, u32)> = (1..)
        .zip(once.iter().chain(&once))
        .map(|(i, &(title, secs))| (i.to_string(), title, secs))
        .collect();
    let twice: Vec<(&str, &str, u32)> =
        twice.iter().map(|(p, t, s)| (p.as_str(), *t, *s)).collect();
    assert_eq!(find(&album, &twice), None);

    // Two "Noon"s fit as well as each other, so neither has the credits.
    let tied = with(&[
        ("3", "Dawn", 400),
        ("4", "Noon", 600),
        ("5", "Noon", 600),
        ("6", "Dusk", 500),
    ]);
    let on = |place: &str| {
        placed(
            &[&album],
            false,
            &dc_release(&tied, &[(place, "Diver", "Bass")]),
        )
    };
    assert_eq!((on("4"), on("5")), (rows(&[]), rows(&[])));
    assert_eq!(on("3"), rows(&[("Diver", "Bass", "#1")]));
    // So do two halves of an album that are far apart, each alone.
    let halves = [("Dawn", 400), ("Noon", 600), ("Dusk", 500), ("Rope", 300)];
    let mut apart = vec![("1", "Dawn", 400), ("2", "Noon", 600)];
    apart.extend(["3", "4", "5", "6", "7", "8"].map(|position| (position, "Cam", 90)));
    apart.extend([("9", "Dusk", 500), ("10", "Rope", 300)]);
    assert_eq!(find(&halves, &apart), None);
    // Nor if they are the wrong way round, with lengths or without.
    apart.rotate_left(8);
    assert_eq!(find(&halves, &apart), None);
    let untimed: Vec<(&str, &str, u32)> = apart.iter().map(|&(p, t, _)| (p, t, 0)).collect();
    assert_eq!(find(&halves, &untimed), None);
    // Nor has a track so far from the rest that the run is as good without it.
    let rest = [("Noon", 600), ("Dusk", 500), ("Rope", 300)];
    let far = |before: usize, after: usize| {
        let mut set = vec![("1", "Dawn", 400)];
        set.extend([("2", "Cam", 90)].repeat(before));
        set.extend([("3", "Noon", 600), ("4", "Dusk", 500)]);
        set.extend([("5", "Cam", 90)].repeat(after));
        set.push(("6", "Rope", 300));
        let credits = [
            ("1", "First", "Bass"),
            ("4", "Diver", "Bass"),
            ("6", "Last", "Bass"),
        ];
        let album = [&[("Dawn", 400)], &rest[..]].concat();
        let found = placed(&[&album], false, &dc_release(&set, &credits));
        let names = found.map(|c| c.into_iter().map(|c| c.0).collect::<Vec<_>>());
        names.unwrap_or_default()
    };
    assert_eq!(far(1, 1), ["First", "Diver", "Last"]);
    assert_eq!(far(3, 0), ["Diver", "Last"]);
    assert_eq!(far(0, 3), ["First", "Diver"]);
    // Or if it is as good to pass "Noon" by, on the way from "Dusk" to "Rope".
    let mut album = vec![("Dawn", 400), ("Dusk", 500)];
    album.extend([("I", 90), ("II", 95), ("III", 100), ("IV", 105)]);
    album.extend([("Noon", 600), ("Rope", 300), ("Tide", 350)]);
    let mut set = vec![("1", "Dawn", 400), ("2", "Dusk", 500), ("3", "Noon", 600)];
    set.extend([
        ("4", "Cam", 800),
        ("5", "Belt", 810),
        ("6", "Mole", 820),
        ("7", "Oar", 830),
    ]);
    set.extend([("8", "Rope", 300), ("9", "Tide", 350)]);
    let mut nearer = set.clone();
    nearer.swap(2, 6);
    for (set, noon) in [(&set, false), (&nearer, true)] {
        let tracks: Vec<Track> = album
            .iter()
            .map(|&(t, s)| Track::new(t, s * 1_000))
            .collect();
        let lines: Vec<Track> = set
            .iter()
            .map(|&(_, t, s)| Track::new(t, s * 1_000))
            .collect();
        let found: Vec<usize> = align(&tracks, &lines).1.into_iter().map(|p| p.0).collect();
        let expected: &[usize] = if noon {
            &[0, 1, 6, 7, 8]
        } else {
            &[0, 1, 7, 8]
        };
        assert_eq!(found, expected);
    }
    // Two thousand tracks on both sides are not compared.
    let long = [("Dawn", 400)].repeat(2_001);
    let lines = [("1", "Dawn", 400)].repeat(2_001);
    assert_eq!(find(&long, &lines), None);

    // A hub cannot tell two tracks of one title apart, so both must be credited.
    let album = [("Dawn", 400), ("Interlude", 60), ("Interlude", 61)];
    let set = [
        ("1", "Dawn", 400),
        ("2", "Interlude", 60),
        ("3", "Interlude", 61),
    ];
    let credits = [("2", "One", "Bass"), ("2, 3", "Both", "Bass")];
    assert_eq!(
        placed(&[&album], false, &dc_release(&set, &credits)),
        rows(&[("Both", "Bass", "#2,#3")])
    );
    // It has the whole title, so it takes these for one as well.
    let album = [("Dawn", 400), ("Noon = Midi", 60), ("Noon Midi", 90)];
    let set = [
        ("1", "Dawn", 400),
        ("2", "Noon = Midi", 60),
        ("3", "Noon Midi", 90),
    ];
    assert_eq!(
        placed(&[&album], false, &dc_release(&set, &credits)),
        rows(&[("Both", "Bass", "#2,#3")])
    );
}

#[test]
fn test_volume_credits_go_on_its_tracks_of_the_album() {
    let first: &[(&str, u32)] = &[("Dawn", 400), ("Noon", 600)];
    let whole = [first, &[("Dusk", 500), ("Night", 700)]].concat();
    let volume = dc_release(
        &[("A", "Dusk", 500), ("B", "Night", 700)],
        &[
            ("", "Whole Volume", "Producer, Lacquer Cut By, Artwork By"),
            ("", "Sleeve", "Photography By"),
            ("B", "Diver", "Bass"),
        ],
    );
    // Volumes go on the longest list, though the first one is there too. What is
    // about the volume's own pressing is left out.
    assert_eq!(
        placed(&[first, &whole], true, &volume),
        rows(&[
            ("Whole Volume", "Producer", "#3,#4"),
            ("Diver", "Bass", "#4"),
        ])
    );
    assert_eq!(placed(&[first], true, &volume), None);

    // A role that names one half of the volume is not for all of it. What has the name
    // of a track may be an instrument.
    let halves = [
        ("", "Evening", 0),
        ("A", "Dusk", 500),
        ("", "", 0),
        ("B", "Night", 700),
    ];
    let credits = [
        ("", "Half", "Other [Evening], Producer"),
        ("", "Player", "Bass [Evening Bass]"),
        ("", "Ringer", "Performer [Night]"),
        ("", "Whole Volume", "Producer"),
        ("A", "Diver", "Other [Evening], Bass"),
    ];
    assert_eq!(
        placed(&[&whole], true, &dc_release(&halves, &credits)),
        rows(&[
            ("Player", "Bass [Evening Bass]", "#3,#4"),
            ("Ringer", "Performer [Night]", "#3,#4"),
            ("Whole Volume", "Producer", "#3,#4"),
            ("Diver", "Other [Evening], Bass", "#3"),
        ])
    );
}

#[test]
fn test_set_credits_fill_only_the_classes_no_one_is_in() {
    let credit = |rid: &str, role: &str| DiscogsCreditRow {
        release_id: rid.to_owned(),
        track_pos: "#1".to_owned(),
        artist_name: "Diver".to_owned(),
        role: role.to_owned(),
        ..DiscogsCreditRow::default()
    };
    let mut credits = vec![
        credit("50", "Producer"),
        credit("700", "Producer, Bass [Fretless]"),
        credit("701", "Producer"),
        credit("801", "Mixed By"),
        credit("802", "Bass, Thanks"),
    ];
    // 50 is the album's own, 700 and 701 are sets, 801 and 802 volumes.
    let sets = [("700", false), ("701", false), ("801", true), ("802", true)];
    let sets = sets.map(|(rid, is_volume)| (rid.to_owned(), is_volume));
    let filled = HashSet::from(["p".to_owned()]);
    keep_set_credits(&mut credits, &BTreeMap::from(sets), &filled);
    let kept: Vec<(&str, &str)> = credits
        .iter()
        .map(|c| (c.release_id.as_str(), c.role.as_str()))
        .collect();
    let expected = [
        ("50", "Producer"),
        ("700", "Bass [Fretless]"),
        ("801", "Mixed By"),
        ("801", "Bass"),
    ];
    assert_eq!(kept, expected);
}

#[test]
fn test_set_with_two_versions_of_the_songs_gives_neither_the_others_credits() {
    // A studio record and the same songs live, in one box. The live one is the album.
    let rel = |heading: &str, title: &str, studio: [u32; 4], live: [u32; 4]| {
        let songs = ["Dawn", "Noon", "Dusk", "Rope"];
        let mut tracks = vec![("", "Engine Room", 0)];
        for (pos, (song, secs)) in ["1-1", "1-2", "1-3", "1-4"]
            .iter()
            .zip(songs.iter().zip(studio))
        {
            tracks.push((pos, song, secs));
        }
        if !heading.is_empty() {
            tracks.push(("", heading, 0));
        }
        for (pos, (song, secs)) in ["2-1", "2-2", "2-3", "2-4"]
            .iter()
            .zip(songs.iter().zip(live))
        {
            tracks.push((pos, song, secs));
        }
        let credits = [
            ("1-1 to 1-4", "Studio", "Bass"),
            ("2-1 to 2-4", "Stage", "Bass"),
        ];
        let mut rel = dc_release(&tracks, &credits);
        rel.title = title.to_owned();
        rel
    };
    let album: &[(&str, u32)] = &[("Dawn", 212), ("Noon", 248), ("Dusk", 305), ("Rope", 190)];
    let live = [212, 248, 305, 190];
    let studio = [200, 236, 318, 202];
    let find = |about: &str, rel: &ParsedDiscogsRelease| placed_as(about, &[album], false, rel);
    let stage = rows(&[("Stage", "Bass", "#1,#2,#3,#4")]);

    // Lengths decide. Without them, the songs could be from both halves.
    assert_eq!(find("Live", &rel("Bonus Disc", "Box", studio, live)), stage);
    let untold = find("Live", &rel("Live", "Box", [0; 4], [0; 4]));
    assert!(untold.is_none_or(|credits| credits.is_empty()));

    // An edition with the studio record alone is not the set, with lengths or without.
    let alone = |secs: [u32; 4], title: &str| {
        let songs = ["Dawn", "Noon", "Dusk", "Rope"];
        let tracks: Vec<(&str, &str, u32)> = ["1", "2", "3", "4"]
            .iter()
            .zip(songs.iter().zip(secs))
            .map(|(pos, (song, secs))| (*pos, *song, secs))
            .collect();
        let mut rel = dc_release(&tracks, &[("1", "Studio", "Bass")]);
        rel.title = title.to_owned();
        rel
    };
    assert_eq!(find("Live", &alone(studio, "Engine Room")), None);
    assert_eq!(find("Live", &alone([0; 4], "Engine Room")), None);
    // One length that fits is no proof of the rest.
    assert_eq!(find("Live", &alone([212, 0, 0, 0], "Engine Room")), None);
    // It is another matter if both say that they are live, or neither does.
    let one = rows(&[("Studio", "Bass", "#1")]);
    assert_eq!(find("Live", &alone([0; 4], "Engine Room In Concert")), one);
    assert_eq!(find("", &alone([0; 4], "Engine Room")), one);
    assert_eq!(find("", &alone([0; 4], "Live Engine Room")), None);
    // All a little longer by the pause between tracks: nothing speaks against it.
    assert_eq!(find("", &alone([208, 244, 301, 186], "Engine Room")), one);
    assert_eq!(find("", &alone([204, 240, 297, 182], "Engine Room")), None);
    // But it does not prove anything either.
    assert_eq!(
        find("Live", &alone([208, 244, 301, 186], "Engine Room")),
        None
    );
}

#[test]
fn test_set_without_lengths_must_leave_no_doubt() {
    let album: &[(&str, u32)] = &[("Dawn", 0), ("Noon", 0), ("Dusk", 0), ("Rope", 0)];
    let find = |about: &str, title: &str, tracks: &[(&str, &str, u32)]| {
        let credits = [("3", "Diver", "Bass"), ("5", "Guest", "Oboe")];
        let mut rel = dc_release(tracks, &credits);
        rel.title = title.to_owned();
        placed_as(about, &[album], false, &rel)
    };
    let set = |over: &'static str, inside: &'static str| {
        [
            ("1", "Piston", 0),
            ("2", "Cam", 0),
            ("", over, 0),
            ("3", "Dawn", 0),
            ("4", "Noon", 0),
            ("", inside, 0),
            ("5", "Dusk", 0),
            ("6", "Rope", 0),
        ]
    };
    let both = rows(&[("Diver", "Bass", "#1"), ("Guest", "Oboe", "#3")]);
    // Every heading over the tracks must say of the version what the album does.
    for (about, over, inside, found) in [
        ("", "Harbour Songs", "Side B", true),
        ("", "Harbour Songs", "Live Bonus", false),
        ("", "Harbour Songs Live", "Side B", false),
        ("Live", "Harbour Songs", "Side B", false),
        ("Live", "Harbour Songs Live", "In Concert", true),
        ("Live", "Harbour Songs Live", "Side B", false),
        ("Live", "Live Demos", "Live Demos", false),
        ("Live Acoustic", "Live", "Live", false),
    ] {
        let expected = if found { &both } else { &None };
        let got = find(about, "Box", &set(over, inside));
        assert_eq!(&got, expected, "{about:?}: {over}, {inside}");
    }
    // Where no heading is over the first of them, the title of the set says it.
    let headless = &set("", "Bonus Disc")[3..];
    assert_eq!(find("", "Box", headless), both);
    assert_eq!(find("", "Box Live", headless), None);
    assert_eq!(find("", "Box Live", &set("Side A", "Side B")), both);

    // A title that is in the set twice is left out.
    let mut twice = set("Side A", "Side B").to_vec();
    twice.push(("7", "Dawn", 0));
    assert_eq!(find("", "Box", &twice), rows(&[("Guest", "Oboe", "#3")]));

    // Three of four is too few without lengths, and enough with them. But then a track
    // without one has no proof.
    let some = |secs: [u32; 3]| {
        let timed: &[(&str, u32)] = &[("Dawn", 200), ("Noon", 210), ("Dusk", 220), ("Rope", 230)];
        let tracks = [
            ("1", "Dawn", secs[0]),
            ("2", "Noon", secs[1]),
            ("3", "Dusk", secs[2]),
        ];
        let credits = [("1", "Diver", "Bass"), ("3", "Guest", "Oboe")];
        placed(&[timed], false, &dc_release(&tracks, &credits))
    };
    assert_eq!(some([0; 3]), None);
    assert_eq!(some([200, 210, 220]), both);
    assert_eq!(some([200, 210, 0]), rows(&[("Diver", "Bass", "#1")]));
    let two = [("1", "Dawn", 200), ("2", "Noon", 210)];
    let timed = [("Dawn", 200), ("Noon", 210), ("Dusk", 220), ("Rope", 230)];
    assert_eq!(placed(&[&timed], false, &dc_release(&two, &[])), None);
}

#[test]
fn test_set_leaves_the_people_an_album_has_as_they_are() {
    // Alex Smith plays bass on both of the album's own editions, by ID and by name.
    // The set has another Alex Smith as producer, and someone the album does not know.
    let mut tables = SourceTables::default();
    for (rid, artist_id, name, role) in [
        ("1", "42", "Alex Smith", "Bass"),
        ("2", "", "Alex Smith", "Bass"),
        ("3", "87", "Alex Smith (2)", "Producer"),
        ("3", "90", "Robin Gray", "Mixed By"),
    ] {
        if tables.discogs_release.iter().all(|r| r.id != rid) {
            tables.discogs_release.push(DiscogsReleaseRow {
                id: rid.to_owned(),
                ..DiscogsReleaseRow::default()
            });
            tables.discogs_track.push(DiscogsTrackRow {
                release_id: rid.to_owned(),
                seq: "1".to_owned(),
                position: "1".to_owned(),
                title: "Dawn".to_owned(),
            });
        }
        tables.discogs_credit.push(DiscogsCreditRow {
            release_id: rid.to_owned(),
            track_pos: "1".to_owned(),
            artist_id: artist_id.to_owned(),
            artist_name: name.to_owned(),
            role: role.to_owned(),
            ..DiscogsCreditRow::default()
        });
    }
    let set = BTreeMap::from([("3".to_owned(), false)]);
    keep_set_credits(&mut tables.discogs_credit, &set, &HashSet::new());
    let releases = DiscogsSelector::Releases(["1", "2", "3"].map(str::to_owned).to_vec());
    let part = build_discogs_part(&tables, &releases, &BuildOptions::detail_only());
    let Some(part) = part.ok().flatten() else {
        unreachable!("no part");
    };
    let people: Vec<&str> = part.p.iter().map(|who| who.0.as_str()).collect();
    assert_eq!(people, ["42", "90"]);
    // The album is still on the bass player's page.
    let pages = derive_people_dc(&part, true, false);
    assert!(pages.iter().any(|(who, _)| who == "42"), "{pages:?}");
}

#[test]
fn test_compiled_albums_have_the_credits_of_the_sets_that_were_read() {
    let tmp = tempfile::tempdir().ok();
    assert!(tmp.is_some());
    let Some(tmp) = tmp else { return };
    // Albums 1 and 3 are in the box, and 3 has an entry of its own and a release without a
    // master too. Album 2 is two volumes, one of them without a master. Album 4 is one
    // edition of 3's entry, 7 is one of the box, and 6 of an entry that is gone. Album 5 is
    // two releases without a master.
    let w = World {
        mb: vec![
            (11, 1, "One", "Dawn/Noon"),
            (12, 2, "Two", "Cam/Belt/Rope/Tide"),
            (13, 3, "Three", "Piston/Valve"),
            (14, 4, "Three", "Piston/Valve"),
            (15, 5, "Five", "Reef"),
            (16, 6, "Six", "Quay"),
            (17, 7, "Box", "Piston/Valve/Dawn/Noon"),
        ],
        dc: vec![
            (601, 60, "Three", "Piston/Valve"),
            (602, 60, "Three", "Piston/Valve"),
            (801, 80, "Volume 1", "Cam/Belt"),
            (802, 0, "Volume 2", "Rope/Tide"),
            (803, 80, "Volume 1", "Cam/Belt"),
            (1001, 100, "Box", "Piston/Valve/Dawn/Noon"),
            (1002, 100, "Box", "Piston/Valve/Dawn/Noon"),
            (701, 0, "Five", "Reef"),
            (702, 0, "Six", "Quay"),
            (703, 0, "Three", "Piston/Valve"),
            (704, 0, "Three", "Piston/Valve"),
            (705, 0, "Five", "Reef"),
        ],
        // 703 opens album 4, which has nothing from it: an edition is all that album has.
        pairs: vec![(14, 703, "url"), (13, 704, "url"), (15, 705, "url")],
        album_urls: vec![(3, 60)],
    };
    let credits = |rid: u32| match rid {
        601 => vec![("Own", "Recorded By", "1 to 2")],
        602 => vec![("Mixer", "Mixed By", "")],
        801 => vec![("Vol One", "Producer", "")],
        802 => vec![("Vol Two", "Producer", "")],
        1001 => vec![
            ("Whole Box", "Producer", ""),
            ("Other Record", "Producer, Recorded By", "1 to 2"),
            ("Its Own", "Producer", "3 to 4"),
        ],
        // The box and a volume again, which no one has read.
        _ => vec![("Not Read", "Producer", "1 to 4")],
    };
    let verdicts = [
        VERDICT_HEADER,
        &w.row(11, 1001, "holds", TWO, ""),
        &w.row(12, 801, "part", TWO, ""),
        &w.row(12, 802, "part", TWO, ""),
        &w.row(13, 1001, "holds", TWO, "dm:60"),
        &w.row(14, 602, "edition", TWO, ""),
        &w.row(14, 601, "holds", TWO, ""),
        &w.row(16, 702, "edition", TWO, ""),
        &w.row(17, 1001, "edition", TWO, ""),
        &w.row(15, 701, "same", TWO, ""),
    ];
    let verdicts = CodeLinkVerdicts::parse(&verdicts.concat());
    assert!(verdicts.is_ok(), "{verdicts:?}");

    let (mut gids, mut albums, mut lists) = (String::new(), String::new(), String::new());
    for &(rel, rg, title, tracks) in &w.mb {
        let gid = album_gid(rg);
        gids += &format!("{rg}\t{gid}\n");
        albums += &format!("{rg}\t{gid}\t{title}\t0\t0\t2020\t0\t\n");
        for track in tracks.split('/') {
            lists += &format!("{rg}\t{gid}\t{title}\t\t{rel}\t{track}\t0\n");
        }
    }
    let masters = [(60, 601), (80, 801), (100, 1001)]
        .map(|(mid, rid)| format!("{mid}\t{rid}\tM\t0\t{{Rock}}\t{{}}\t{{}}\t{{}}\n"));
    let (mut releases, mut tracks, mut people) = (String::new(), String::new(), String::new());
    for &(rid, mid, title, list) in &w.dc {
        releases +=
            &format!("{rid}\t{mid}\t{title}\t0\t{{G{rid}}}\t{{S{rid}}}\t{{}}\t{{}}\t2\tt\n");
        for (n, track) in list.split('/').enumerate() {
            tracks += &format!("{rid}\t{n}\t{n}\t{track}\t-1\n");
        }
        for (name, role, on) in credits(rid) {
            people += &format!("{rid}\t{on}\t0\t{name}\t{role}\n");
        }
    }
    let codes = "111111111111\t601\t60\tThree\t2\n222222222222\t602\t60\tThree\t2\n";
    let more = [
        ("FROM discogs.release_identifier i", codes),
        (
            "FROM discogs.release_credit c WHERE c.release_id = r.id) FROM",
            &releases,
        ),
        ("SELECT release_id, seq, COALESCE", &tracks),
        ("SELECT release_id, COALESCE(track_pos", &people),
        ("WHERE rg.id = ANY", &*lists),
        ("SELECT id, gid::text FROM mb.release_group", &gids),
        ("FROM mb.release_group rg LEFT JOIN rep", &albums),
        ("SELECT m.release, m.position", ""),
        ("FROM discogs.master m", &masters.concat()),
    ];
    let mut xml = String::from("<releases>");
    for &(rid, mid, title, tracks) in &w.dc {
        xml += &format!("<release id=\"{rid}\"><title>{title}</title>");
        if mid > 0 {
            xml += &format!("<master_id>{mid}</master_id>");
        }
        xml += &format!("<genres><genre>G{rid}</genre></genres>");
        xml += &format!("<styles><style>S{rid}</style></styles>");
        xml += &format!("<companies><company><id>{rid}</id><name>Room {rid}</name>");
        xml += "<entity_type_name>Recorded At</entity_type_name></company></companies>";
        xml += "<extraartists>";
        for (name, role, on) in credits(rid) {
            xml += &format!("<artist><name>{name}</name><role>{role}</role>");
            xml += &format!("<tracks>{on}</tracks></artist>");
        }
        xml += "</extraartists><tracklist>";
        for (n, track) in (1..).zip(tracks.split('/')) {
            xml += &format!("<track><position>{n}</position><title>{track}</title></track>");
        }
        xml += "</tracklist></release>";
    }
    let releases_xml = tmp.path().join("sets.xml.gz");
    write_gz(&releases_xml, (xml + "</releases>").as_bytes());

    // These queries are the album build's own, so they go before the mock's.
    let psql = w.mock(tmp.path());
    let path = tmp.path().join("psql.json");
    let theirs = fs::read(&path).unwrap_or_default();
    let theirs: Vec<(String, String)> = serde_json::from_slice(&theirs).unwrap_or_default();
    let theirs = theirs.iter().map(|(text, rows)| (&text[..], &rows[..]));
    write_rules(&path, &more.into_iter().chain(theirs).collect::<Vec<_>>());
    let pg = PgClient::new(psql.to_string_lossy().as_ref());
    let needs = LookupNeeds::for_namespaces(&[NamespaceId::Albums]);
    let lookups = SharedLookups::load(&pg, needs, None, &verdicts.unwrap_or_default());
    let (generation, out_dir) = ("2026-12", tmp.path().join("out"));
    let (Ok(lookups), Ok(blobs)) = (lookups, BlobStore::new(&out_dir)) else {
        unreachable!("no lookups or no blob store");
    };
    let build = |derived: &DerivedLinksMap, log: LinkLog| {
        build_albums_with_shards(
            &pg,
            &lookups,
            derived,
            None,
            Some(&releases_xml),
            log,
            false,
            &out_dir,
            &tmp.path().join("work"),
            generation,
            1,
            &blobs,
            16,
            16,
        )
    };
    // An override may link album 1 to the whole box. Then it has the release already.
    let mut forced = DerivedLinksMap::default();
    let link = DerivedLink {
        tier: TIER_OVERRIDE_FORCE.to_owned(),
        dc_id: "dm:100".to_owned(),
    };
    forced
        .mb_to_link
        .insert(format!("m:{}", album_gid(1)), link);
    forced
        .dc_master_to_mb_key
        .insert(100, format!("m:{}", album_gid(1)));
    let with_override = build(&forced, LinkLog::default());
    assert!(with_override.is_ok(), "albums failed: {with_override:?}");
    let links = load_set_links(&pg, &lookups.verdicts, &forced).unwrap_or_default();
    let of_box: Vec<&str> = links[&1001]
        .iter()
        .map(|l| l.album.title.as_str())
        .collect();
    assert_eq!(of_box, ["Three"]);

    // A box that is not as it was read gives nothing, though it is refused as before.
    let mut then = w.clone();
    then.dc[5].3 = "Piston/Valve/Dawn/Noon/Bonus";
    let old = [
        VERDICT_HEADER,
        &w.row(11, 1001, "holds", TWO, ""),
        &then.row(13, 1001, "holds", TWO, "dm:60"),
        &w.row(13, 601, "same", TWO, ""),
    ];
    let old = CodeLinkVerdicts::parse(&old.concat()).unwrap_or_default();
    let needs = LookupNeeds::for_namespaces(&[NamespaceId::Albums]);
    let Ok(old) = SharedLookups::load(&pg, needs, None, &old) else {
        unreachable!("no lookups");
    };
    assert_eq!(old.verdicts.on(3, "dm:100".to_owned()), Verdict::Refused);
    let links = load_set_links(&pg, &old.verdicts, &DerivedLinksMap::default());
    let links = links.unwrap_or_default();
    let of_box: Vec<&str> = links[&1001]
        .iter()
        .map(|l| l.album.title.as_str())
        .collect();
    assert_eq!(of_box, ["One"]);

    let link_log = tmp.path().join("links.tsv");
    let log = LinkLog::create(Some(&link_log)).unwrap_or_default();
    let built = build(&DerivedLinksMap::default(), log);
    assert!(built.is_ok(), "albums failed: {built:?}");
    let log = fs::read_to_string(&link_log).unwrap_or_default();
    let lines: BTreeSet<String> = (1..=7)
        .fold(log, |log, rg| {
            log.replace(&format!("m:{}", album_gid(rg)), &rg.to_string())
        })
        .lines()
        .map(|line| line.replace('\t', " "))
        .collect();
    let expected = [
        "1 s 1001", "2 v 801", "2 v 802", "3 e 60", "3 m 60", "3 r 704", "3 s 1001", "4 a 703",
        "4 r 602", "5 r 701", "5 r 705", "6 r 702", "7 r 1001",
    ];
    assert_eq!(Vec::from_iter(&lines), expected);
    let Ok(built) = built else { return };
    let open = |out_dir: &Path, namespaces: Vec<(NamespaceId, NamespaceMeta)>| {
        let namespaces = namespaces.into_iter();
        let manifest = Manifest {
            schema_version: CLIENT_MAX_SCHEMA,
            generation_id: generation.to_owned(),
            unicode_version: ATLAS_UNICODE_VERSION.to_owned(),
            created_at_unix: 1_796_083_200,
            namespaces: namespaces
                .map(|(ns, meta)| (ns.as_u16().to_string(), meta))
                .collect(),
            blobs: BTreeMap::new(),
            changed_in_gen: None,
        };
        let path = out_dir.join("v1").join(generation).join("manifest.json");
        let manifest = serde_json::to_vec(&manifest).unwrap_or_default();
        assert!(write_atomic(&path, &manifest).is_ok());
        let archive = OfflineArchive::open(out_dir.to_str().unwrap_or(""), Some(generation), None);
        let Ok(archive) = archive else {
            unreachable!("archive did not open");
        };
        archive
    };
    let archive = open(&out_dir, vec![(NamespaceId::Albums, built.albums.0)]);
    // Who has a credit of a class, and on which tracks.
    let credited = |key: &str, class: &str| -> Vec<(String, Option<Vec<i64>>)> {
        let album = archive.get_json::<AlbumRecord>(NamespaceId::Albums, key.as_bytes());
        let Some(part) = album.ok().flatten().and_then(|a| a.dc_p) else {
            return Vec::new();
        };
        let sheets = part.e.iter().filter_map(|e| part.s[e.1].get(class));
        let credit = |(who, on): &(usize, Option<Vec<i64>>)| (part.p[*who].1.clone(), on.clone());
        sheets.flatten().map(credit).collect()
    };
    let by = |name: &str, on: Option<Vec<i64>>| (name.to_owned(), on);
    let album = |rg: i32| format!("m:{}", album_gid(rg));
    let own = [by("Its Own", Some(vec![0, 1]))];
    assert_eq!(credited(&album(1), "p"), own);
    let both = [
        by("Vol One", Some(vec![0, 1])),
        by("Vol Two", Some(vec![2, 3])),
    ];
    assert_eq!(credited(&album(2), "p"), both);
    // Its own entry names someone who recorded it, but no producer.
    assert_eq!(
        credited(&album(3), "p"),
        [by("Other Record", Some(vec![0, 1]))]
    );
    assert_eq!(credited(&album(3), "r"), [by("Own", Some(vec![0, 1]))]);
    // An album that is one edition of it has the credits of that one alone.
    assert_eq!(credited(&album(3), "m"), [by("Mixer", None)]);
    assert_eq!(credited(&album(4), "m"), [by("Mixer", None)]);
    assert_eq!(credited(&album(4), "r"), []);
    // The box is still an entry of its own, whole.
    assert_eq!(credited("dm:100", "p").len(), 4);

    // And its studio.
    let rooms = |rg: i32| -> Vec<String> {
        let album = archive.get_json::<AlbumRecord>(NamespaceId::Albums, album(rg).as_bytes());
        let studios = album.ok().flatten().map_or(vec![], |a| a.st_co);
        studios.into_iter().map(|s| s.n).collect()
    };
    assert_eq!(rooms(4), ["Room 602"]);
    assert_eq!(rooms(3), ["Room 601", "Room 602", "Room 704"]);

    // The same without the XML. A barcode and an address lead to the album that a release
    // is, and those of the master to the one that has it whole.
    let out_dir = tmp.path().join("from_pg");
    let Ok(blobs) = BlobStore::new(&out_dir) else {
        unreachable!("no blob store");
    };
    let (derived, work) = (DerivedLinksMap::default(), tmp.path().join("work"));
    let albums = build_albums_with_shards(
        &pg,
        &lookups,
        &derived,
        None,
        None,
        LinkLog::default(),
        false,
        &out_dir,
        &work,
        generation,
        1,
        &blobs,
        16,
        16,
    );
    let codes = build_barcode_with_shards(
        &pg, &lookups, &derived, None, &out_dir, &work, generation, 1, &blobs, 16,
    );
    let addresses = build_redirects_with_shards(
        &pg,
        &lookups,
        &derived,
        &out_dir,
        &work,
        generation,
        1,
        &blobs,
        Some(16),
    );
    let (Ok(albums), Ok(codes), Ok(addresses)) = (albums, codes, addresses) else {
        unreachable!("a part of the archive failed");
    };
    let from_pg = open(
        &out_dir,
        vec![
            (NamespaceId::Albums, albums.albums.0),
            (NamespaceId::IdBarcode, codes.0),
            (NamespaceId::Redirects, addresses.0),
        ],
    );
    let read = |archive: &OfflineArchive, key: &str| {
        let record = archive.get_json::<AlbumRecord>(NamespaceId::Albums, key.as_bytes());
        let Some(record) = record.ok().flatten() else {
            unreachable!("no {key}");
        };
        let people = record.dc_p.map_or(vec![], |part| part.p);
        let people: Vec<String> = people.into_iter().map(|p| p.1).collect();
        (people, record.g, record.s, record.tr.len())
    };
    let names = |of: &str, rids: &[u32]| -> Vec<String> {
        rids.iter().map(|rid| format!("{of}{rid}")).collect()
    };
    for archive in [&archive, &from_pg] {
        // The genres are those of the releases that the credits are from, or of the master.
        for (rg, who, rids) in [
            (4, "Mixer", &[602][..]),
            (5, "Not Read", &[701, 705]),
            (6, "Not Read", &[702]),
        ] {
            let expected = (vec![who.to_owned()], names("G", rids), names("S", rids), 0);
            assert_eq!(read(archive, &album(rg)), expected);
        }
        let (_, genres, styles, _) = read(archive, &album(3));
        assert_eq!((genres, styles), (vec!["Rock".to_owned()], vec![]));
        // A set or a volume gives an album credits and nothing else.
        for rg in [1, 2] {
            let (_, genres, styles, _) = read(archive, &album(rg));
            assert_eq!((genres, styles), (vec![], vec![]));
        }
        // The box shows the tracks of its main release, which are not the album's to show.
        assert_eq!(read(archive, &album(7)).3, 0);
        assert_eq!(read(archive, "dm:100").3, 4);
    }
    let found = |code: &str| -> Vec<String> {
        let record = from_pg.get_json::<BarcodeRecord>(NamespaceId::IdBarcode, code.as_bytes());
        let record = record.ok().flatten();
        record.map_or(vec![], |r| r.c.into_iter().map(|c| c.id).collect())
    };
    assert_eq!(found("222222222222"), [album(4)]);
    assert_eq!(found("111111111111"), [album(3)]);
    let opens = |key: &str| {
        let record = from_pg.get_json::<RedirectRecord>(NamespaceId::Redirects, key.as_bytes());
        record.ok().flatten().and_then(|r| r.to)
    };
    assert_eq!(opens("dr:602"), Some(album(4)));
    assert_eq!(opens("dm:60"), Some(album(3)));
}

/// A small mirror for `link_steps`. Album N has artist N, credit N and release N1; entry
/// `dr:N` is release N, and `dm:N` has the releases that name it.
#[derive(Default)]
struct Mirror {
    rows: BTreeMap<&'static str, String>,
    lookups: SharedLookups,
}

impl Mirror {
    fn add(&mut self, query: &'static str, row: String) {
        *self.rows.entry(query).or_default() += &(row + "\n");
    }

    /// Tracks are written "Low Tide 200/Breakwater", with the seconds if they are known.
    fn tracks(&mut self, query: &'static str, release: i32, tracks: &str) {
        for (n, track) in tracks.split('/').filter(|t| !t.is_empty()).enumerate() {
            let (title, secs) = track.rsplit_once(' ').unwrap_or((track, ""));
            let (title, secs) = secs.parse().map_or((track, 0), |secs: i32| (title, secs));
            let row = if query == "FROM mb.track t" {
                format!("{release}\t1\t{n}\t{title}\t{}\tf", secs * 1_000)
            } else {
                format!("{release}\t{n}\t{n}\t{title}\t{secs}")
            };
            self.add(query, row);
        }
    }

    fn mb(&mut self, id: i32, artist: &str, title: &str, tracks: &str) {
        let (rg, release) = (album_gid(id), id * 10 + 1);
        let gid = parse_uuid_bytes(&rg).unwrap_or_default();
        self.lookups.mb_rg_id_to_gid.insert(id, gid);
        self.add(
            "FROM mb.release_group rg",
            format!("{id}\t{rg}\t{artist}\t{title}\t{release}\t{id}\t1"),
        );
        self.mb_release(id, release, title, tracks);
        self.add(
            "FROM mb.artist_credit_name",
            format!("{id}\t{id}\t{artist}"),
        );
        self.add(
            "FROM mb.artist",
            format!("{id}\t{artist}\t{artist}\t{}", release_gid(id)),
        );
    }

    fn mb_release(&mut self, album: i32, release: i32, title: &str, tracks: &str) {
        let row = format!("{release}\t{album}\t{title}\t\t{}", release_gid(release));
        self.add("FROM mb.release", row);
        self.tracks("FROM mb.track t", release, tracks);
    }

    /// A release with artist 7, in a master or (0) without one.
    fn dc(&mut self, release: i32, master: i32, artist: &str, title: &str, tracks: &str) {
        let row = format!("{release}\t{master}\t{title}\t{{7}}\t{{\"{artist}\"}}\t0");
        self.add("FROM discogs.release", row);
        self.tracks("FROM discogs.release_track", release, tracks);
    }

    fn master(&mut self, id: i32, artist: &str, title: &str) {
        let row = format!("{id}\t0\t{{\"{artist}\"}}\t{title}\t{{7}}");
        self.add("FROM discogs.master m", row);
    }

    fn edit(&mut self, query: &'static str, from: &str, to: &str) {
        let rows = self.rows.entry(query).or_default();
        assert!(rows.contains(from), "no {from:?} in {rows}");
        *rows = rows.replace(from, to);
    }

    /// The same year for every release on both sides that has none.
    fn date(&mut self, year: i32) {
        self.edit("FROM discogs.release", "\t0\n", &format!("\t{year}\n"));
        let releases = self.rows["FROM mb.release"].lines();
        let ids: Vec<String> = releases
            .filter_map(|r| Some(r.split_once('\t')?.0.into()))
            .collect();
        for id in ids {
            self.add("FROM mb.release_country", format!("{id}\t{year}"));
        }
    }

    /// The links of the steps, which do not depend on the order of the rows.
    fn links(&self, overrides: &LinkOverrides, left_out: &str) -> Vec<String> {
        let links = self.links_from(overrides, left_out, |rows| rows.join("\n"));
        let turned = |rows: Vec<&str>| rows.into_iter().rev().collect::<Vec<_>>().join("\n");
        assert_eq!(links, self.links_from(overrides, left_out, turned));
        links
    }

    fn links_from(
        &self,
        overrides: &LinkOverrides,
        left_out: &str,
        order: fn(Vec<&str>) -> String,
    ) -> Vec<String> {
        let Ok(tmp) = tempfile::tempdir() else {
            return vec![];
        };
        let rows = self.rows.iter().map(|(query, rows)| {
            // Only these are asked for in order.
            let is_ordered = *query == "FROM discogs.release_track";
            let rows = rows.trim_end_matches('\n');
            let turned = || order(rows.split('\n').collect());
            (
                *query,
                if is_ordered {
                    rows.to_owned()
                } else {
                    turned()
                },
            )
        });
        // The first needle that is found answers, so the longest come first.
        let mut rows: Vec<(&str, String)> = rows.collect();
        rows.sort_by_key(|(query, _)| std::cmp::Reverse(query.len()));
        let rules: Vec<(&str, &str)> = rows.iter().map(|(q, r)| (*q, r.as_str())).collect();
        let pg = PgClient::new(
            write_mock_psql(tmp.path(), &rules)
                .to_string_lossy()
                .as_ref(),
        );
        let links = compute_derived_links(&pg, &self.lookups, overrides, left_out, tmp.path());
        assert!(links.is_ok(), "{links:?}");
        let Ok(links) = links else { return vec![] };
        let all = &links.summary;
        assert_eq!(all.total_accepted as usize, links.mb_to_link.len());
        assert_eq!(
            all.accepted_auto_dm + all.accepted_auto_dr,
            all.total_accepted
        );
        let by_step: u64 = all.accepted_by_step.values().sum();
        assert_eq!(by_step as usize, links.step_links.len());
        let gids: Vec<&str> = links.step_links.iter().map(|l| l.rg_gid.as_str()).collect();
        assert!(gids.is_sorted());
        let lines = links.step_links.iter().map(|l| {
            let mark = &links.mb_to_link[&format!("m:{}", l.rg_gid)];
            let tier = format!("{TIER_LINK_STEP}{}", l.step.to_ascii_lowercase());
            assert_eq!((&mark.dc_id, &mark.tier), (&l.entry, &tier));
            let id = |gid: &str| gid[24..].trim_start_matches('0').to_owned();
            let (rg, mb) = (id(&l.rg_gid), id(&l.mb_release));
            format!("{rg} {} {} {mb} {}", l.entry, l.step, l.dc_release)
        });
        lines.collect()
    }

    /// The links of all five steps.
    fn all_links(&self) -> Vec<String> {
        self.links(&LinkOverrides::default(), "")
    }
}

const TIDES: &str = "Low Tide 200/Breakwater 180/Night Ferry 240/Lamp Room 215/Spring Tide 199";

#[test]
fn test_link_steps_find_pairs_by_names_rare_titles_and_lengths() {
    let mut m = Mirror::default();
    // Names: neither side has a track in common with the other.
    m.mb(1, "The Tugs", "Harbour Songs", "");
    m.dc(
        901,
        0,
        "Tugs, The (2)",
        "Harbour songs!",
        "Rope 100/Chain 110",
    );
    m.date(1999);
    // Rare titles: the album has another name.
    m.mb(2, "Quay", "First", "Alder/Birch/Cedar/Damson/Elder/Fir");
    m.dc(
        902,
        0,
        "Quay",
        "Erstes Album",
        "Alder/Birch/Cedar/Damson/Elder/Fir",
    );
    // The titles of these are on too many releases to be rare. Five lengths find them,
    // and none do not.
    let common = "One 301/Two 302/Three 300/Four 304/Five 305";
    m.mb(3, "Counting House", "Sums", common);
    m.dc(
        903,
        0,
        "Counting House",
        "Rechnen",
        "One 304/Two 299/Three 303/Four 304/Five 305",
    );
    m.mb(4, "Tally", "Sums", "One/Two/Three/Four/Five/Six");
    m.dc(904, 0, "Tally", "Rechnen", "One/Two/Three/Four/Five/Six");
    for n in 0..201 {
        m.dc(
            2_000 + n,
            0,
            &format!("Band {n}"),
            "Numbers",
            "One/Two/Three/Four/Five/Six",
        );
    }
    // One rare title is enough with an artist in common, if the artist is somebody.
    for (id, ours, theirs) in [(5, "Slip", "Slip"), (6, "Various Artists", "Various")] {
        let tracks = format!("One 100/Two 110/Slipway {id} 120");
        m.mb(id, ours, "Dry Dock", &tracks);
        m.dc(900 + id, 0, theirs, "Trockendock", &tracks);
    }
    m.edit(
        "FROM discogs.release",
        "{7}\t{\"Various\"}",
        "{194}\t{\"Various\"}",
    );
    m.edit(
        "FROM mb.artist",
        &release_gid(6),
        "89ad4ac3-39f7-470e-963a-56509c546377",
    );
    // The same title and list by somebody else, and by nobody they share a name with.
    m.mb(7, "Pier", "Swell", "Undertow 100/Groyne 110/Jetty 120");
    m.dc(
        907,
        0,
        "Somebody",
        "Swell",
        "Undertow 100/Groyne 110/Jetty 120",
    );
    m.mb(8, "Dock", "Hull", "Bilge 100/Keel 110/Mast 120");
    m.dc(908, 0, "Somebody", "Deck", "Bilge 100/Keel 110/Mast 120");
    let found = [
        "1 dr:901 E 11 901",
        "2 dr:902 D 21 902",
        "3 dr:903 D 31 903",
        "5 dr:905 D 51 905",
        "7 dr:907 D 71 907",
    ];
    assert_eq!(m.all_links(), found);
    // The compiler makes none of step D's links.
    assert_eq!(m.links(&LinkOverrides::default(), LEFT_OUT), found[..1]);
}

#[test]
fn test_link_steps_search_no_further_than_they_were_judged() {
    let list = |name: &str, n: std::ops::Range<i32>| {
        n.map(|n| format!("{name} {}", "x".repeat(n as usize)))
            .collect::<Vec<_>>()
            .join("/")
    };
    // 30 albums and 30 entries of one name are searched, and 31 are too many. The label
    // makes one pair the best.
    for (albums, found) in [(30, 1), (31, 0)] {
        let mut m = Mirror::default();
        for n in 1..=albums {
            m.mb(n, "Band", "Demo", "");
        }
        for n in 1..=30 {
            m.dc(900 + n, 0, "Band", "Demo", "");
        }
        m.date(1999);
        m.add("FROM mb.release_label", "11\tQuay\t\\N".into());
        m.add("FROM discogs.release_label", "901\tQuay\t".into());
        assert_eq!(m.all_links().len(), found);
        // An entry that has an album still counts.
        m.lookups.dc_rel_to_mb_rel_id.insert(930, 9_999);
        assert_eq!(m.all_links().len(), found);
    }
    // Three titles that 71 albums and 70 entries have are too many pairs, too.
    for (albums, found) in [(71, 1), (72, 0)] {
        let mut m = Mirror::default();
        let tracks = "Alder 100/Birch 110/Cedar 120";
        for n in 1..=albums {
            m.mb(n, &format!("Ours {n}"), &format!("Album {n}"), tracks);
        }
        for n in 1..=70 {
            m.dc(
                900 + n,
                0,
                &format!("Theirs {n}"),
                &format!("Entry {n}"),
                tracks,
            );
        }
        m.edit("FROM discogs.release", "Entry 1\t", "Album 1\t");
        m.edit("FROM discogs.release", "Theirs 1\"", "Ours 2\"");
        m.edit("FROM discogs.release", "Album 1\t", "Entry 1\t");
        assert_eq!(m.all_links().len(), found);
        m.lookups.dc_rel_to_mb_rel_id.insert(970, 9_999);
        assert_eq!(m.all_links().len(), found);
    }
    // Only the ten rarest titles count. Here they are the ten that the entry lacks.
    for (lacks, found) in [(9, 1), (10, 0)] {
        let mut m = Mirror::default();
        let shared = list("Shared", 1..51);
        m.mb(
            1,
            "Band",
            "Ours",
            &format!("{shared}/{}", list("Rare", 1..lacks + 1)),
        );
        m.dc(
            901,
            0,
            "Band",
            "Theirs",
            &format!("{shared}/{}", list("Other", 1..lacks + 1)),
        );
        m.dc(902, 0, "Someone", "Else", &shared);
        m.dc(903, 0, "Someone", "New", &list("Rare", 1..lacks + 1));
        assert_eq!(m.all_links().len(), found);
    }
}

#[test]
fn test_link_steps_leave_alone_what_is_linked_refused_or_denied() {
    let mut m = Mirror::default();
    for id in 1..=6 {
        let (artist, title) = (format!("Boat {}", "x".repeat(id)), "Harbour Songs");
        let tracks = TIDES.replace("Tide", &format!("Tide{id}"));
        m.mb(id as i32, &artist, title, &tracks);
        m.dc(900 + id as i32, 0, &artist, title, &tracks);
    }
    // Album 1 has a master, 2 a release without one. Entry 903 has another album.
    m.lookups.mb_rg_id_to_dc_master.insert(1, 50);
    m.lookups.lone_rel_rg_ids.insert(77, vec![2]);
    let lone = "SELECT id FROM discogs.release WHERE master_id IS NULL";
    m.add(lone, "77".into());
    m.lookups.dc_rel_to_mb_rel_id.insert(903, 5);
    // Readers refuse album 4's entry, and an override denies album 5's.
    let card = Card {
        rg_gid: album_gid(4),
        entry: "dr:904".into(),
        mb_release: release_gid(41),
        dc_release: 904,
        mb_print: String::new(),
        dc_print: String::new(),
    };
    let ruling = Ruling {
        verdict: Verdict::Refused,
        word: "related".to_owned(),
        card,
        mb_release_id: 41,
        ask: None,
        is_sure: false,
        is_linked: false,
        by_url: false,
        by_two: None,
    };
    let place = (4, "dr:904".to_owned());
    m.lookups.verdicts.by_place.insert(place, ruling);
    // Other albums have an entry that is a master, and a later album of the same songs.
    let boat = |n: i32| format!("Boat {n}");
    let tides = |n: i32| TIDES.replace("Tide", &format!("Tide{n}"));
    for n in 7..=10 {
        m.mb(n, &boat(n), "Harbour Songs", &tides(n));
        m.mb(n + 10, &boat(n), "Harbour Songs (Reissue)", &tides(n));
    }
    // The derived linker takes album 7 to master 57, so entry 907 is left for album 17.
    // It takes 8 to entry 908 and 9 to master 59, and nothing is left for 18 and 19.
    for n in [7, 9] {
        let title = format!("5{n}\t0\t");
        m.master(50 + n, &boat(n), "Harbour Songs");
        m.edit("FROM discogs.master m", &title, &format!("5{n}\t5{n}1\t"));
        m.dc(501 + 10 * n, 50 + n, &boat(n), "Harbour Songs", &tides(n));
    }
    m.dc(907, 0, &boat(7), "Harbour Songs", &tides(7));
    m.dc(908, 0, &boat(8), "Harbour Songs", &tides(8));
    let eight = "908\t0\tHarbour Songs\t{7}\t{\"Boat 8\"}\t0";
    m.edit("FROM discogs.release", eight, &format!("{eight}\t5"));
    // Master 60 has an album that the crosswalk links.
    m.master(60, &boat(10), "Harbour Songs");
    m.dc(601, 60, &boat(10), "Harbour Songs", &tides(10));
    m.lookups.dc_master_to_rg_gid.insert(60, [9; 16]);
    let deny = format!(r#"{{"deny": [["m:{}", "dr:905"]]}}"#, album_gid(5));
    let overrides = LinkOverrides::from_json_str(&deny).unwrap_or_default();
    let left = ["6 dr:906 A 61 906", "17 dr:907 C 171 907"];
    assert_eq!(m.links(&overrides, ""), left);
    // No other verdict will do either. A refusal is `Open` when `lookups` has lifted it.
    for verdict in [Verdict::Open, Verdict::Unclear] {
        if let Some(ruling) = m.lookups.verdicts.by_place.values_mut().next() {
            ruling.verdict = verdict;
        }
        assert_eq!(m.links(&overrides, ""), left);
    }
    // Album 5 is linked without the override, and 4 if nobody read the pair.
    m.lookups.verdicts.by_place.clear();
    let all = [&["4 dr:904 A 41 904", "5 dr:905 A 51 905"], &left[..]].concat();
    assert_eq!(m.all_links(), all);
}

#[test]
fn test_link_steps_leave_alone_what_readers_refused_before_it_changed() {
    const SONGS: &str = "Low Tide/Breakwater";
    let mut w = World {
        mb: vec![(11, 1, "Harbour Songs", SONGS)],
        dc: vec![(901, 0, "Harbour Songs", SONGS)],
        ..World::default()
    };
    let row = w.row(11, 901, "different", "claude-opus+gpt-astra", "");
    // As it was read, with another title, and with a master.
    for (master, title) in [
        (0, "Harbour Songs"),
        (0, "Harbour Songs (EP)"),
        (50, "Harbour Songs"),
    ] {
        w.dc = vec![(901, master, title, SONGS)];
        for (rows, links) in [(vec![], 1), (vec![&*row], 0)] {
            let mut m = Mirror {
                lookups: w.with(&rows).0,
                ..Mirror::default()
            };
            m.mb(1, "The Tugs", "Harbour Songs", SONGS);
            m.dc(901, master as i32, "The Tugs", title, SONGS);
            if master > 0 {
                m.master(master as i32, "The Tugs", "Harbour Songs");
            }
            assert_eq!(m.all_links().len(), links, "{master} {title}");
        }
    }
}

#[test]
fn test_link_steps_leave_alone_an_album_that_is_one_edition() {
    const REMIX: &str = "Low Tide (Fog Mix)/Breakwater (Fog Mix)/Night Ferry (Fog Mix)";
    let w = World {
        mb: vec![(11, 1, "Harbour Songs", REMIX)],
        dc: vec![(502, 50, "Harbour Songs", REMIX)],
        ..World::default()
    };
    let edition = w.row(11, 502, "edition", TWO, "");
    for (rows, links) in [
        (vec![], vec!["1 dr:903 B 11 903"]),
        (vec![&*edition], vec![]),
    ] {
        let mut m = Mirror {
            lookups: w.with(&rows).0,
            ..Mirror::default()
        };
        m.mb(1, "The Tugs", "Harbour Songs", REMIX);
        m.dc(903, 0, "The Tugs", "Harbour Songs", REMIX);
        assert_eq!(m.all_links(), links);
    }
}

#[test]
fn test_a_master_has_a_release_of_its_own() {
    // Master 51 names a release of 50 as its main one, so the derived linker has only 50
    // for it, and the steps find the album linked. Other releases of 50 do not count.
    let mut m = Mirror::default();
    m.mb(1, "The Tugs", "Harbour Songs", TIDES);
    m.dc(901, 50, "The Tugs", "Harbour Songs", TIDES);
    m.dc(902, 50, "The Tugs", "Harbour Songs", "Rope 90");
    for (id, artist) in [(50, "The Tugs"), (51, "Somebody")] {
        let row = format!("{id}\t901\t{{\"{artist}\"}}\tHarbour Songs\t{{7}}");
        m.add("FROM discogs.master m", row);
    }
    assert!(m.all_links().is_empty());
    m.edit("FROM discogs.master m", "50\t901", "50\t0");
    assert_eq!(m.all_links(), ["1 dm:50 A 11 901"]);
}

#[test]
fn test_link_steps_take_nothing_unknown_for_agreement() {
    let entry = |title: &str, tracks: &str, credit: &str| {
        let mut m = Mirror::default();
        m.mb(1, "Alma & Bert", title, tracks);
        m.rows.insert(
            "FROM mb.artist_credit_name",
            "1\t91\tAlma\n1\t92\tBert\n".into(),
        );
        let gid = release_gid(9);
        let artists = format!("91\tAlma\tAlma\t{gid}\n92\tBert\tBert\t{gid}\n");
        m.rows.insert("FROM mb.artist", artists);
        m.dc(901, 50, "Alma", title, tracks);
        m.add("FROM discogs.master m", format!("50\t0\t{credit}"));
        m.all_links()
    };
    let two = "Alder/Birch";
    assert_eq!(
        entry("Duets", two, "{Alma}\tDuets\t{7}"),
        ["1 dm:50 B 11 901"]
    );
    // It may have several artists, or other numbers in its title.
    assert!(entry("Duets", two, "{}\tDuets\t{}").is_empty());
    assert!(entry("Duets", two, "{Alma}\t\t{7}").is_empty());
    // Step D wants no numbers, and only no other volume.
    for (title, links) in [("", 1), ("Duets, Vol. 3", 0)] {
        let credit = format!("{{Alma}}\t{title}\t{{7}}");
        assert_eq!(
            entry("Duets, Vol. 2", TIDES, &credit).len(),
            links,
            "{title}"
        );
    }
    // Various Artists without a list needs to know that the entry is not Various.
    let mut m = Mirror::default();
    m.mb(1, "Various Artists", "Duets", "");
    m.dc(901, 50, "Various Artists", "Duets", two);
    m.date(1999);
    m.add(
        "FROM discogs.master m",
        "50\t0\t{Alma,Bert}\tDuets\t{7,8}".into(),
    );
    assert_eq!(m.all_links(), ["1 dm:50 E 11 901"]);
    m.edit(
        "FROM discogs.master m",
        "{Alma,Bert}\tDuets\t{7,8}",
        "{}\tDuets\t{}",
    );
    assert!(m.all_links().is_empty());
}

#[test]
fn test_link_steps_compare_the_editions_that_fit_best() {
    let mut m = Mirror::default();
    // The second release on either side has the same list. The list names them. Of two
    // with the same titles, the lengths choose.
    m.mb(
        1,
        "The Tugs",
        "Harbour Songs",
        "Low Tide 200/Breakwater 180",
    );
    m.mb_release(1, 12, "Harbour Songs", TIDES);
    m.master(50, "The Tugs", "Harbour Songs");
    m.dc(
        501,
        50,
        "The Tugs",
        "Harbour Songs",
        "Low Tide 200/Lamp Room 215/Rope 90",
    );
    m.dc(
        502,
        50,
        "The Tugs",
        "Harbour Songs",
        &TIDES.replace("00", "50").replace("15", "55"),
    );
    m.dc(503, 50, "The Tugs", "Harbour Songs", TIDES);
    // The second half of a title counts as the title, but not for its place.
    m.mb(2, "Quay", "Swell", "Undertow/Groyne/Jetty/Slipway/Crane");
    let halves = "Sog = Undertow/Buhne = Groyne/Mole = Jetty/Slipway/Kran";
    m.dc(902, 0, "Quay", "Swell", halves);
    // One title in common is one, whatever its halves add.
    m.mb(4, "Pier", "Tide", &["Sog = Undertow"; 4].join("/"));
    let one = "Sog = Undertow/Groyne/Jetty/Slipway";
    m.dc(904, 0, "Pier", "Tide", one);
    m.date(1999);
    // A data track is no track, and neither is a heading.
    m.mb(3, "Dock", "Hull", "Bilge 100/Keel 110");
    m.add("FROM mb.track t", "31\t1\t9\tVideo\t1000\tt".into());
    m.dc(903, 0, "Dock", "Hull", "Bilge 100/Keel 110");
    m.add("FROM discogs.release_track", "903\t9\t\tBonus\t0".into());
    let links = ["1 dm:50 A 12 503", "2 dr:902 E 21 902", "3 dr:903 A 31 903"];
    assert_eq!(m.all_links(), links);
}

#[test]
fn test_link_steps_tell_neighbours_apart() {
    let mut m = Mirror::default();
    let two = "Alder 100/Birch 110";
    let five = "Cedar 100/Damson 110/Elder 120/Fir 130/Gorse 140";
    let off = "Cedar 104/Damson 114/Elder 120/Fir 130/Gorse 140";
    // Each pair has names of its own, and only the first of each two is linked.
    let pairs = [
        ("Songs (1999)", "Songs (Promo 1999)", two, two),
        ("Songs (1999)", "Songs (Promo 2001)", two, two),
        ("Songs (Live)", "Songs (Live Promo)", two, two),
        ("Songs (Live)", "Songs (Promo)", two, two),
        ("Songs, Vol. II", "Songs Volume Two (Promo)", five, five),
        ("Songs, Vol. II", "Songs Volume Three (Promo)", five, five),
        ("Songs", "Songs", five, &off.replace("104", "103")),
        ("Songs", "Songs", five, off),
        ("Songs, Vol. 44732", "Songs, Vol. 44732 (Promo)", five, five),
        ("Songs, Vol. 44732", "Songs, Vol. 50797 (Promo)", five, five),
        ("Songs (44732)", "Songs (Promo 50797)", two, two),
    ];
    for (n, (ours, theirs, mb, dc)) in (1..).zip(pairs) {
        let artist = format!("Band {}", "x".repeat(n as usize));
        let own = |tracks: &str| tracks.replace(' ', &format!("{n} "));
        m.mb(n, &artist, ours, &own(mb));
        m.dc(900 + n, 0, &artist, theirs, &own(dc));
    }
    let albums = |m: &Mirror| -> Vec<i32> {
        let links = m.all_links().into_iter();
        links
            .filter_map(|l| l.split(' ').next()?.parse().ok())
            .collect()
    };
    assert_eq!(albums(&m), [1, 3, 5, 7, 9]);

    // Without a track list, the year must agree, and neither Various nor a single will do.
    let mut m = Mirror::default();
    for n in 1..=4 {
        m.mb(n, &format!("Band {}", "x".repeat(n as usize)), "Songs", "");
        let nine = "A/B/C/D/E/F/G/H/I";
        m.dc(
            900 + n,
            0,
            &format!("Band {}", "x".repeat(n as usize)),
            "Songs",
            nine,
        );
    }
    m.date(1999);
    m.edit("FROM mb.release_country", "11\t1999", "11\t1998");
    m.edit("FROM mb.release_country", "21\t1999", "21\t1997");
    m.edit(
        "FROM mb.release_group rg",
        "Band xxx\t",
        "Various Artists\t",
    );
    m.edit(
        "FROM mb.artist",
        &release_gid(3),
        "89ad4ac3-39f7-470e-963a-56509c546377",
    );
    m.edit(
        "FROM discogs.release",
        "{7}\t{\"Band xxx\"}",
        "{194}\t{Various}",
    );
    m.edit("FROM mb.release_group rg", "\t4\t1\n", "\t4\t2\n");
    assert_eq!(albums(&m), [1]);
}

#[test]
fn test_link_steps_know_an_artist_by_every_name() {
    let mut m = Mirror::default();
    // An alias, a sort name turned round, a link to the Discogs artist, another credit,
    // two artists for a duo, both kinds of nobody, a name that is only close, one that
    // only another album credits the artist by, and one that this album does.
    let names = [
        ("Alma", "Alma Costa"),
        ("Бор", "Bor Ivan"),
        ("Carp", "Someone Else"),
        ("Dace", "Dace & Eel"),
        ("Gar Hake", "Gar,Hake"),
        ("Various Artists", "Various"),
        ("[unknown]", "No Artist"),
        ("Finch", "Finches"),
        ("Alma", "A. Costa"),
        ("DJ Al & Bo", "DJ Al"),
    ];
    for (n, (ours, theirs)) in (1..).zip(names) {
        // Every album has tracks of its own, and the names decide: E needs both.
        let title = format!("Record {}", "x".repeat(n as usize));
        let tracks = |side: &str| format!("One {side}{n}/Two {side}{n}/Shared {n}/Also {n}");
        m.mb(n, ours, &title, &tracks("ours"));
        m.dc(900 + n, 0, theirs, &title, &tracks("theirs"));
    }
    m.date(1999);
    m.edit(
        "FROM discogs.release",
        "903\t0\tRecord xxx\t{7}",
        "903\t0\tRecord xxx\t{33}",
    );
    m.edit(
        "FROM discogs.release",
        "{7}\t{\"Various\"}",
        "{194}\t{Various}",
    );
    m.edit(
        "FROM discogs.release",
        "{7}\t{\"No Artist\"}",
        "{118760}\t{\"No Artist\"}",
    );
    m.edit(
        "FROM discogs.release",
        "{7}\t{\"Gar,Hake\"}",
        "{8,9}\t{Gar,\"Hake (2)\"}",
    );
    m.add("FROM mb.artist_alias", "1\tAlma Costa\tCosta, Alma".into());
    m.add("FROM mb.artist_alias", "2\tБор\tIvan, Bor".into());
    m.add("FROM crosswalk.artist_mb_discogs", "3\t33".into());
    // Credit 4 names a second artist, so the whole credit is "Dace & Eel".
    m.edit("FROM mb.release_group rg", "\tDace\t", "\tDace & Eel\t");
    m.add("FROM mb.artist_credit_name", "4\t40\tEel".into());
    m.edit(
        "FROM mb.artist",
        &release_gid(6),
        "89ad4ac3-39f7-470e-963a-56509c546377",
    );
    m.edit(
        "FROM mb.artist",
        &release_gid(7),
        "125ec42a-7229-4250-afc5-e057484327fe",
    );
    // Artist 10 is DJ Al on this album alone.
    m.edit(
        "FROM mb.artist_credit_name",
        "10\t10\tDJ Al & Bo",
        "10\t10\tDJ Al\n10\t41\tBo",
    );
    m.edit(
        "FROM mb.artist",
        "10\tDJ Al & Bo\tDJ Al & Bo",
        "10\tAlbert\tAlbert",
    );
    // Album 9 is by artist 1, whom another album credits as "A. Costa".
    m.edit("FROM mb.artist_credit_name", "9\t9\tAlma", "9\t1\tAlma");
    m.mb(11, "A. Costa", "Other", "Alone");
    m.edit("FROM mb.artist_credit_name", "11\t11\t", "11\t1\t");
    let links = m.all_links();
    let albums: Vec<&str> = links.iter().filter_map(|l| l.split(' ').next()).collect();
    assert_eq!(albums, ["1", "2", "3", "4", "5", "6", "7", "10"]);
}

#[test]
fn test_link_steps_want_two_artists_in_common_where_both_name_several() {
    let mut m = Mirror::default();
    // Bert goes by "Al Bert" on an album that has a candidate, and by "Bertie" on one that
    // has none. "Rat, Bert" only sorts him.
    let theirs = [
        "Alma,Cass",
        "Alma,Bert",
        "Alma",
        "Alma,\"Al Bert\"",
        "Alma,\"Rat, Bert\"",
        "Alma,Bertie",
        "Bert,Cass",
    ];
    for (id, names) in (1..).zip(theirs) {
        let title = format!("Duets {}", "x".repeat(id as usize));
        let tracks = format!("Alder{id}/Birch{id}");
        m.mb(id, "Alma & Bert", &title, &tracks);
        m.dc(900 + id, 0, &format!("names {id}"), &title, &tracks);
        let ids = if names.contains(',') {
            "{17,18}"
        } else {
            "{17}"
        };
        let from = format!("{{7}}\t{{\"names {id}\"}}");
        m.edit(
            "FROM discogs.release",
            &from,
            &format!("{ids}\t{{{names}}}"),
        );
    }
    // A single track wants as many artists, or it waits for step C.
    m.mb(10, "Alma & Bert", "Solo", "Cedar 100");
    m.dc(910, 0, "Alma", "Solo", "Cedar 100");
    m.mb(8, "Al Bert", "Other", "Damson");
    m.dc(908, 0, "Al Bert", "Other", "Elder");
    m.mb(9, "Bertie", "Other", "Damson");
    let both = |id: i32| format!("{id}\t91\tAlma\n{id}\t92\tBert\n");
    let credits: String = [1, 2, 3, 4, 5, 6, 7, 10].map(both).concat();
    // Album 7 names Bert twice, who is still one.
    let alone = "7\t92\tAl Bert\n8\t92\tAl Bert\n9\t92\tBertie\n";
    m.rows.insert("FROM mb.artist_credit_name", credits + alone);
    let artists = format!(
        "91\tAlma\tAlma\t{0}\n92\tBert\tRat, Bert\t{0}\n",
        release_gid(9)
    );
    m.rows.insert("FROM mb.artist", artists);
    let links = [
        "2 dr:902 B 21 902",
        "3 dr:903 B 31 903",
        "4 dr:904 B 41 904",
        "10 dr:910 C 101 910",
    ];
    assert_eq!(m.all_links(), links);
}

#[test]
fn test_link_steps_choose_between_entries_by_what_else_agrees() {
    let mut m = Mirror::default();
    // Entries 9N1 and 9N2 have the list of album N. Without a sign the higher ID wins.
    let list = |n: i32, tracks: &str| tracks.replace(' ', &format!("{n} "));
    let five = "Alder 100/Birch 110/Cedar 120/Damson 130/Elder 140";
    for n in 1..=12 {
        let artist = format!("Band {}", "x".repeat(n as usize));
        m.mb(n, &artist, "Harbour Songs", &list(n, five));
        for entry in [901, 902] {
            m.dc(entry + 10 * n, 0, &artist, "Harbour Songs", &list(n, five));
        }
    }
    let track = "FROM discogs.release_track";
    m.edit(
        "FROM mb.release",
        "21\t2\tHarbour Songs\t\t",
        "21\t2\tHarbour Songs\t0 1234 56789 05\t",
    );
    m.add(
        "FROM discogs.release_identifier",
        "921\t123456789 05\n922\t12345678906".into(),
    );
    // A label alone, a label with its number, and "Not On Label", which is none.
    let ours = "31\tThe Quay\t\\N\n41\tQuay\tQY-007\n51\tNot On Label\t\\N";
    let theirs = "931\tQuay (3)\tQY 1\n941\tQuay\tQY 7\n942\tQuay\tQY 8\n951\tNot On Label\t";
    m.add("FROM mb.release_label", ours.into());
    m.add("FROM discogs.release_label", theirs.into());
    // The nearer year. The artist whom a link names, too.
    m.add("FROM mb.release_country", "61\t1999".into());
    m.edit(
        "FROM discogs.release",
        "961\t0\tHarbour Songs\t{7}\t{\"Band xxxxxx\"}\t0",
        "961\t0\tHarbour Songs\t{7}\t{\"Band xxxxxx\"}\t2001",
    );
    m.edit(
        "FROM discogs.release",
        "962\t0\tHarbour Songs\t{7}\t{\"Band xxxxxx\"}\t0",
        "962\t0\tHarbour Songs\t{7}\t{\"Band xxxxxx\"}\t2004",
    );
    m.add("FROM crosswalk.artist_mb_discogs", "7\t33".into());
    m.edit(
        "FROM discogs.release",
        "971\t0\tHarbour Songs\t{7}",
        "971\t0\tHarbour Songs\t{33}",
    );
    // The title without a bracket, where one track is off in both.
    m.edit(
        "FROM discogs.release",
        "982\t0\tHarbour Songs\t",
        "982\t0\tHarbour Songs (Promo)\t",
    );
    for entry in [981, 982] {
        m.edit(
            track,
            &format!("{entry}\t0\t0\tAlder8\t100"),
            &format!("{entry}\t0\t0\tFir8\t200"),
        );
    }
    // More lengths that fit, and more titles in common.
    m.edit(track, "992\t0\t0\tAlder9\t100", "992\t0\t0\tAlder9\t200");
    m.edit(track, "1002\t0\t0\tAlder10\t100", "1002\t0\t0\tFir10\t100");
    // As many tracks, where half of the titles are in common: in 1012 one is there twice.
    m.edit("FROM mb.track t", "111\t1\t4\tElder11\t140000\tf\n", "");
    for entry in [1011, 1012] {
        for (at, title, secs) in [(0, "Alder11", 100), (1, "Birch11", 110)] {
            m.edit(
                track,
                &format!("{entry}\t{at}\t{at}\t{title}\t{secs}"),
                &format!("{entry}\t{at}\t{at}\tOther{at}\t0"),
            );
        }
        for (at, title, secs) in [(2, "Cedar11", 120), (3, "Damson11", 130)] {
            m.edit(
                track,
                &format!("{entry}\t{at}\t{at}\t{title}\t{secs}"),
                &format!("{entry}\t{at}\t{at}\t{title}\t0"),
            );
        }
    }
    m.edit(track, "1011\t4\t4\tElder11\t140\n", "");
    m.edit(track, "1012\t4\t4\tElder11\t140", "1012\t4\t4\tOther0\t0");
    m.add("FROM mb.release_country", "111\t1999".into());
    for entry in [1011, 1012] {
        let row = format!("{entry}\t0\tHarbour Songs\t{{7}}\t{{\"Band xxxxxxxxxxx\"}}\t");
        m.edit(
            "FROM discogs.release",
            &format!("{row}0"),
            &format!("{row}1999"),
        );
    }
    let links = m.all_links();
    let entries = links
        .iter()
        .filter_map(|l| l.split(' ').nth(1)?.strip_prefix("dr:"));
    let entries: Vec<&str> = entries.collect();
    let best = [
        "912", "921", "931", "941", "952", "961", "971", "981", "991", "1001", "1011", "1022",
    ];
    assert_eq!(entries, best);
}

#[test]
fn test_link_keys_drop_what_editions_add() {
    let keys = Keys::new();
    assert!(keys.is_ok(), "{keys:?}");
    let Ok(keys) = keys else { return };
    assert_eq!(letters("Møller & Söhne, Ａ—1"), "møllerandsohneａ1");
    assert_eq!(letters(" ?! "), "?!");
    assert_eq!(keys.name("Tugs, The (2)"), keys.name("The Tugs"));
    assert_eq!(keys.name("Theatre"), "theatre");
    let plain = keys.track("Low Tide");
    for title in [
        "Low Tide (feat. Quay)",
        "Low Tide [with A] ",
        "Low Tide - 2009 Digital Remaster",
    ] {
        assert_eq!(keys.track(title), plain, "{title}");
    }
    assert_ne!(keys.track("Low Tide (Live)"), plain);

    // How far two album titles are apart.
    let apart = |a: &str, b: &str| {
        let theirs: BTreeMap<u64, u8> = keys.album(b, 3).into_iter().rev().collect();
        let shared = keys.album(a, 2).into_iter();
        shared
            .filter_map(|(key, kind)| Some(kind + theirs.get(&key)?))
            .min()
    };
    for (a, b, distance) in [
        ("Harbour Songs", "HARBOUR SONGS!", Some(0)),
        ("Harbour Songs", "Harbour Songs (Deluxe) [2009]", Some(1)),
        ("Harbour Songs EP", "Harbour Songs", Some(1)),
        ("Harbour Songs", "Harbour Songs - Expanded Edition", Some(1)),
        ("Harbour Songs", "Hafenlieder = Harbour Songs", Some(1)),
        ("Tides", "Ebbe = Marée = Tides", Some(1)),
        ("Ebbe = Marée = Tides", "Tides", None),
        ("Low Tide", "Low Tide / Breakwater", Some(2)),
        ("Harbour Songs", "Quay: Harbour Songs", Some(2)),
        ("Quay", "Quay - Harbour Songs", Some(2)),
        ("Harbour Songs", "Harbour Song", None),
    ] {
        assert_eq!(apart(a, b), distance, "{a} | {b}");
    }

    assert_eq!(keys.numbers("Vol. 2 of 10, 2"), ["10", "2"]);
    assert_eq!(
        keys.volumes("Songs, Vol. II"),
        keys.volumes("Songs Volume Two")
    );
    assert_eq!(keys.volumes("Part 02 No. 3"), ["2", "3"]);
    assert!(keys.volumes("Two Volumes").is_empty());
    assert_eq!(keys.versions("Songs (LIVE)"), keys.versions("In Concert"));
    assert_ne!(keys.versions("Songs (Live)"), keys.versions("Alive"));
    assert_eq!(keys.catalogue_number("qy-007 A"), "QY7A");
    assert_eq!(keys.barcode("0 1234-5678 905"), Some(12_345_678_905));
    assert_eq!(
        (keys.barcode("000123456"), keys.barcode("12345678905x")),
        (None, None)
    );
}

/// What MusicBrainz puts into `mbdump-derived`, which is under CC BY-NC-SA 3.0, by the list
/// `DERIVED_TABLE_LIST` of its server.
const NOT_CC0: &str = "annotation area_annotation area_tag artist_annotation artist_meta \
    artist_tag event_annotation event_meta event_tag genre_annotation instrument_annotation \
    instrument_tag label_annotation label_meta label_tag medium_index place_annotation place_meta \
    place_tag recording_annotation recording_meta recording_tag release_annotation \
    release_group_annotation release_group_meta release_group_tag release_meta release_tag \
    series_annotation series_tag tag tag_relation work_annotation work_meta work_tag";

/// The first name in `code` of a table that is not under CC0. `tag` and `annotation` are also
/// ordinary words, so they count only as a table of `mb` or as a Parquet file.
fn not_cc0(code: &str) -> Option<String> {
    let code = code.to_lowercase().replace('"', "");
    code.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.'))
        .find_map(|name| {
            let parts: Vec<&str> = name.split('.').collect();
            let found = (0..parts.len()).find(|&n| {
                let is_name = parts[n].contains('_')
                    || (n > 0 && parts[n - 1] == "mb")
                    || parts.get(n + 1) == Some(&"parquet");
                is_name && NOT_CC0.split(' ').any(|table| table == parts[n])
            });
            found.map(|n| parts[n].to_owned())
        })
}

#[test]
fn test_nothing_reads_the_tables_of_musicbrainz_that_are_not_cc0() -> std::io::Result<()> {
    for code in [
        "FROM mb.tag t JOIN x",
        "FROM mirror.mb.tag",
        "FROM mb.\"tag\"",
        "dir.join(\"tag.parquet\")",
    ] {
        assert_eq!(not_cc0(code).as_deref(), Some("tag"), "{code}");
    }
    for code in ["FROM MB.RELEASE_GROUP_META", "in cdtoc release_group_meta;"] {
        assert_eq!(not_cc0(code).as_deref(), Some("release_group_meta"));
    }
    assert_eq!(not_cc0("let tag = mb.release; // annotation"), None);

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut left: Vec<PathBuf> = ["crates/atlas-compiler/src", "curation", "scripts"]
        .map(|dir| root.join(dir))
        .into();
    while let Some(path) = left.pop() {
        if path.is_dir() {
            for entry in fs::read_dir(&path)? {
                left.push(entry?.path());
            }
        } else if path
            .extension()
            .is_some_and(|e| ["rs", "py", "sh", "sql"].iter().any(|kind| e == *kind))
        {
            let code = fs::read_to_string(&path)?;
            assert_eq!(not_cc0(&code), None, "{}", path.display());
        }
    }
    Ok(())
}

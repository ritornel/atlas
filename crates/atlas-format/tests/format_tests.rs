#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;

use atlas_format::AtlasFormatError;
use atlas_format::caps::{
    CorpusCensus, MAX_OVERFLOW_RAW_BYTES, MAX_STRING_BYTES_PARSE, MAX_TITLE_CANDIDATES_PARSE,
    MAX_URLS_PARSE,
};
use atlas_format::codec::{
    ObjectClass, ZstdDict, compress_blob, compress_shard, decode_shard_payload,
    decode_verified_blob, decode_zstd_bounded, train_dict,
};
use atlas_format::dur_ds::{
    DEFAULT_TOL_DS, DUR_FLAG_TRUNCATED, DUR_SATURATED_DS, DurCellKey, DurEntry, decode_dur_cell,
    encode_dur_cell, match_entry_stage3a, match_entry_stage3b, ms_to_ds, parse_uuid_bytes,
    probe_cells_stage3a, probe_cells_stage3b,
};
use atlas_format::envelope::{
    FLAG_DICT, FLAG_ZSTD, MerkleTree, encode_rma1_shard, leaf_hash, verify_merkle_proof,
    verify_rma1_shard,
};
use atlas_format::manifest::{
    LATEST_DOMAIN, LatestPayload, Manifest, NamespaceMeta, ROOT_DOMAIN, RootKeyEntry, RootPayload,
    SignatureEntry, SignedJson, compute_key_id, encode_strict_base64, parse_canonical_ns_id,
    parse_strict_json, validate_blake3_hex, validate_generation_id, verify_signed_latest,
    verify_signed_root,
};
use atlas_format::normalize::{
    TitleMatchTier, barcode_title_hash, build_title_key, decode_discid, encode_discid,
    is_allowlisted_outbound_url, norm_unicode, normalize_barcode, strip_subtitle,
    strip_trailing_parentheticals, strip_trailing_release_type, title_index_keys, title_query_keys,
};
use atlas_format::records::validate_namespace_record;
use atlas_format::registry::{
    NamespaceId, blob_rel_path, shard_gen_rel_path, shard_id, shard_rel_path,
};
use atlas_format::sentinels::{
    DISCOGS_NO_ARTIST, DISCOGS_UNKNOWN_ARTIST, DISCOGS_VARIOUS, SPECIAL_PURPOSE_MB_ARTISTS,
    is_special_purpose_discogs_artist, is_special_purpose_mb_artist,
};
use atlas_format::shard::{
    OverflowStub, RecordKind, ShardRecord, encode_overflow_stub, encode_sorted_records,
    lookup_record, parse_overflow_stub, parse_shard_records, reassemble_overflow,
};
use ed25519_dalek::{Signer, SigningKey};

#[test]
fn registry_table_and_paths_match_frozen_spec() {
    assert_eq!(NamespaceId::ALL.len(), 13);
    assert_eq!(NamespaceId::from_u16(1), Some(NamespaceId::Albums));
    assert_eq!(NamespaceId::from_u16(2), Some(NamespaceId::AlbumExtra));
    assert_eq!(NamespaceId::from_u16(3), Some(NamespaceId::People));
    assert_eq!(NamespaceId::from_u16(4), Some(NamespaceId::IdDiscId));
    assert_eq!(NamespaceId::from_u16(5), Some(NamespaceId::IdCdStubs));
    assert_eq!(NamespaceId::from_u16(6), Some(NamespaceId::IdBarcode));
    assert_eq!(NamespaceId::from_u16(7), Some(NamespaceId::IdDurDs));
    assert_eq!(NamespaceId::from_u16(8), Some(NamespaceId::IdTitle));
    assert_eq!(NamespaceId::from_u16(9), Some(NamespaceId::Redirects));
    assert_eq!(NamespaceId::from_u16(10), Some(NamespaceId::GidRedirects));
    assert_eq!(
        NamespaceId::from_u16(16),
        Some(NamespaceId::Layer2Muziekweb)
    );
    assert_eq!(
        NamespaceId::from_u16(17),
        Some(NamespaceId::Layer2AcousticBrainz)
    );
    assert_eq!(NamespaceId::from_u16(32), Some(NamespaceId::Layer3Wiki));
    assert_eq!(NamespaceId::from_u16(11), None);

    for &ns in NamespaceId::ALL {
        let spec = ns.spec();
        assert_eq!(1u32 << spec.default_depth, spec.default_n_shards);
        assert_eq!(spec.is_binary_dur, ns == NamespaceId::IdDurDs);
    }

    assert_eq!(
        shard_rel_path("2026-12", NamespaceId::Albums, 0x004a2).unwrap(),
        "v1/2026-12/albums/004a2.bin"
    );
    assert_eq!(
        shard_rel_path("2026-12-2", NamespaceId::IdDurDs, 0x1ffff).unwrap(),
        "v1/2026-12-2/id/dur_ds/1ffff.bin"
    );
    assert_eq!(
        shard_gen_rel_path(NamespaceId::Layer3Wiki, 0).unwrap(),
        "layer3/wiki/00000.bin"
    );
    assert!(shard_rel_path("2026-12-0", NamespaceId::Albums, 0).is_err());
    assert!(shard_gen_rel_path(NamespaceId::Albums, 1 << 20).is_err());

    let zero_hex = "0".repeat(64);
    assert_eq!(
        blob_rel_path(&zero_hex).unwrap(),
        format!("v1/blobs/{zero_hex}.zst")
    );
    assert!(blob_rel_path(&"A".repeat(64)).is_err());
}

#[test]
fn golden_vector_rma1_merkle_and_shard_bytes_are_deterministic() {
    let n_shards = 4u32;
    let ns = NamespaceId::Albums;
    let key = b"m:11111111-2222-3333-4444-555555555555";
    let sid = shard_id(key, n_shards).unwrap();
    let expected_sid = {
        let h = blake3::hash(key);
        u32::from_le_bytes([
            h.as_bytes()[0],
            h.as_bytes()[1],
            h.as_bytes()[2],
            h.as_bytes()[3],
        ]) & (n_shards - 1)
    };
    assert_eq!(sid, expected_sid);

    let body = br#"{"k":"mb","t":"Golden Vector Record"}"#;
    let raw_payload = encode_sorted_records(
        [ShardRecord {
            key,
            kind: RecordKind::Inline,
            body,
        }],
        Some((sid, n_shards)),
    )
    .unwrap();

    // Uncompressed shard bytes are 100% deterministic across zstd versions.
    let mut payloads: Vec<Vec<u8>> = vec![Vec::new(); n_shards as usize];
    payloads[sid as usize] = raw_payload.clone();

    let leaves: Vec<[u8; 32]> = payloads
        .iter()
        .enumerate()
        .map(|(i, p)| leaf_hash(ns.as_u16(), i as u32, 0, 0, p.len() as u32, p))
        .collect();
    let tree = MerkleTree::build(&leaves).unwrap();
    let root = tree.root();
    let proof = tree.proof(sid).unwrap();
    let wire = encode_rma1_shard(0, 0, raw_payload.len() as u32, &proof, &raw_payload).unwrap();

    // Independently computed frozen spec golden vector (ns_id=1, n_shards=4, depth=2, sid=0).
    const EXPECTED_SID: u32 = 0;
    const EXPECTED_ROOT_HEX: &str =
        "af5330e6f5e76ba0862bf2b04e2e5156757b16e94abdb63db7d1b22ad819d6db";
    const EXPECTED_WIRE_HEX: &str = concat!(
        "524d413102000000000052000000",
        "1c711e2d60c2150152d012732deb81e623e35c0ee32ee21f45e754b69da4271e",
        "c3d084be6358104c9e1a783a6fe8e005d2ab7b6bcab9b9198dd9bc0ae8583d85",
        "26006d3a31313131313131312d323232322d333333332d343434342d",
        "3535353535353535353535350025000000",
        "7b226b223a226d62222c2274223a22476f6c64656e20566563746f72205265636f7264227d"
    );
    assert_eq!(sid, EXPECTED_SID);
    assert_eq!(hex::encode(root), EXPECTED_ROOT_HEX);
    assert_eq!(hex::encode(&wire), EXPECTED_WIRE_HEX);
    assert_eq!(&wire[0..4], b"RMA1");
    assert_eq!(wire[4], 2);
    assert_eq!(wire[5], 0);
    assert_eq!(wire.len(), 14 + 2 * 32 + raw_payload.len());

    let verified = verify_rma1_shard(&wire, ns.as_u16(), sid, 2, &root, None).unwrap();
    assert_eq!(verified.payload, raw_payload.as_slice());

    let rec = lookup_record(verified.payload, key, sid, n_shards)
        .unwrap()
        .unwrap();
    assert_eq!(rec.body, body);
}

#[test]
fn rma1_merkle_tamper_cases_fail_closed() {
    let n_shards = 8u32;
    let ns_id = NamespaceId::IdTitle.as_u16();
    let payload_raw = b"deterministic test payload bytes for tamper check";
    let payload_zst = compress_shard(payload_raw, 3, None).unwrap();

    let mut leaves = Vec::new();
    for sid in 0..n_shards {
        let (fl, ulen, p): (u8, u32, &[u8]) = if sid == 3 {
            (FLAG_ZSTD, payload_raw.len() as u32, &payload_zst)
        } else {
            (0, 0, b"")
        };
        leaves.push(leaf_hash(ns_id, sid, fl, 0, ulen, p));
    }
    let tree = MerkleTree::build(&leaves).unwrap();
    let root = tree.root();
    let proof = tree.proof(3).unwrap();
    let wire =
        encode_rma1_shard(FLAG_ZSTD, 0, payload_raw.len() as u32, &proof, &payload_zst).unwrap();

    // Positive verification + decode
    let ok = verify_rma1_shard(&wire, ns_id, 3, 3, &root, None).unwrap();
    let decoded = decode_shard_payload(
        ok.payload,
        ok.header.flags,
        ok.header.uncompressed_len as usize,
        None,
    )
    .unwrap();
    assert_eq!(decoded, payload_raw);

    // 1-bit flip in payload
    let mut bad_payload = wire.clone();
    let last = bad_payload.len() - 1;
    bad_payload[last] ^= 0x01;
    assert_eq!(
        verify_rma1_shard(&bad_payload, ns_id, 3, 3, &root, None),
        Err(AtlasFormatError::MerkleMismatch)
    );

    // 1-bit flip in Merkle sibling hash
    let mut bad_sib = wire.clone();
    bad_sib[14] ^= 0x80;
    assert_eq!(
        verify_rma1_shard(&bad_sib, ns_id, 3, 3, &root, None),
        Err(AtlasFormatError::MerkleMismatch)
    );

    // Wrong shard_id / wrong ns_id
    assert_eq!(
        verify_rma1_shard(&wire, ns_id, 4, 3, &root, None),
        Err(AtlasFormatError::MerkleMismatch)
    );
    assert_eq!(
        verify_rma1_shard(&wire, NamespaceId::Albums.as_u16(), 3, 3, &root, None),
        Err(AtlasFormatError::MerkleMismatch)
    );

    // Wrong depth
    assert!(matches!(
        verify_rma1_shard(&wire, ns_id, 3, 4, &root, None),
        Err(AtlasFormatError::InvalidRma1Header(_))
    ));

    // Dict flag without zstd flag
    let mut dict_no_zstd = wire.clone();
    dict_no_zstd[5] = FLAG_DICT;
    dict_no_zstd[6..10].copy_from_slice(&42u32.to_le_bytes());
    assert!(matches!(
        verify_rma1_shard(&dict_no_zstd, ns_id, 3, 3, &root, Some(42)),
        Err(AtlasFormatError::InvalidRma1Header(_))
    ));

    // Reserved flag bit set
    let mut reserved = wire.clone();
    reserved[5] = FLAG_ZSTD | 0x04;
    assert!(matches!(
        verify_rma1_shard(&reserved, ns_id, 3, 3, &root, None),
        Err(AtlasFormatError::InvalidRma1Header(_))
    ));

    // Direct verify_merkle_proof negative check
    assert_eq!(
        verify_merkle_proof(&leaves[3], 2, &proof, &root),
        Err(AtlasFormatError::MerkleMismatch)
    );
}

#[test]
fn bounded_zstd_rejects_window_bomb_concatenated_skippable_and_dict_tamper() {
    // 128 MiB window without a declared content size: rejected before decoding
    let oversized_window = [0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x88, 0x09, 0x00, 0x00, 0x78];
    assert!(decode_zstd_bounded(&oversized_window, Some(1), ObjectClass::Shard, None).is_err());

    // Crafted 128 MiB window bomb WITH valid 1-byte FCS (0x20 = single-segment=0, FCS=1B=1)
    // Header: magic(4), FHD=0x00 | (0<<6) -> wait: FCS_Field_Size=1 byte needs FHD bits 7..6 = 00
    // & Single_Segment=1, OR bits 7..6 = 01 (2-byte FCS = value + 256).
    // With FHD = 0x40 (FCS 2-byte, Single_Segment=0), Window_Descriptor = 0x88 (128 MiB),
    // FCS = 0x0000 (= 256 bytes), final RLE block of 256 'a's: block header = (256<<3)|3 = 0x0803.
    let window_bomb_with_fcs = [
        0x28, 0xb5, 0x2f, 0xfd, // magic
        0x40, // FHD: 2-byte FCS, window descriptor present
        0x88, // Window_Descriptor: 128 MiB window (exponent 17 -> log 27 > 20 and > 24)
        0x00, 0x00, // FCS = 0 + 256 = 256 bytes
        0x03, 0x08, 0x00, // last block, RLE, size 256
        b'a',
    ];
    assert_eq!(
        decode_zstd_bounded(&window_bomb_with_fcs, Some(256), ObjectClass::Shard, None),
        Err(AtlasFormatError::ZstdWindowExceeded)
    );
    assert_eq!(
        decode_zstd_bounded(
            &window_bomb_with_fcs,
            Some(256),
            ObjectClass::OverflowSingle,
            None
        ),
        Err(AtlasFormatError::ZstdWindowExceeded)
    );

    // Concatenated frames rejected
    let f1 = compress_shard(b"alpha", 3, None).unwrap();
    let f2 = compress_shard(b"beta", 3, None).unwrap();
    let concat = [f1.as_slice(), f2.as_slice()].concat();
    assert_eq!(
        decode_zstd_bounded(&concat, Some(9), ObjectClass::Shard, None),
        Err(AtlasFormatError::ZstdNotSingleFrame)
    );

    // Trailing empty frame rejected
    let empty_frame = compress_shard(b"", 3, None).unwrap();
    let trailing_empty = [f1.as_slice(), empty_frame.as_slice()].concat();
    assert_eq!(
        decode_zstd_bounded(&trailing_empty, Some(5), ObjectClass::Shard, None),
        Err(AtlasFormatError::ZstdNotSingleFrame)
    );

    // Skippable frame rejected
    let skippable = [0x50, 0x2a, 0x4d, 0x18, 0, 0, 0, 0];
    assert_eq!(
        decode_zstd_bounded(&skippable, Some(0), ObjectClass::Shard, None),
        Err(AtlasFormatError::ZstdNotSingleFrame)
    );
    let trailing_skip = [f1.as_slice(), &skippable].concat();
    assert_eq!(
        decode_zstd_bounded(&trailing_skip, Some(5), ObjectClass::Shard, None),
        Err(AtlasFormatError::ZstdNotSingleFrame)
    );

    // Content size mismatch rejected
    assert!(matches!(
        decode_zstd_bounded(&f1, Some(6), ObjectClass::Shard, None),
        Err(AtlasFormatError::ZstdBadContentSize { .. })
    ));

    // Dict-trained shard round-trip + mismatch + recursive-dict rejection
    let samples: Vec<Vec<u8>> = (0..64)
        .map(|i| {
            format!(r#"{{"k":"mb","t":"Album {i:03}","y":2001,"pt":"Album","g":["Electronic"]}}"#)
                .into_bytes()
        })
        .collect();
    let dict = train_dict(&samples, 8192).unwrap();
    assert_ne!(dict.dict_id(), 0);
    let payload = samples[0].as_slice();
    let compressed = compress_shard(payload, 3, Some(&dict)).unwrap();
    assert_eq!(
        decode_zstd_bounded(
            &compressed,
            Some(payload.len()),
            ObjectClass::Shard,
            Some(&dict)
        )
        .unwrap(),
        payload
    );
    // Missing dict rejected
    assert_eq!(
        decode_zstd_bounded(&compressed, Some(payload.len()), ObjectClass::Shard, None),
        Err(AtlasFormatError::ZstdDictIdMismatch {
            expected: 0,
            actual: dict.dict_id(),
        })
    );
    // Dict not allowed on Dict/MetaBlob/Overflow classes
    assert!(matches!(
        decode_zstd_bounded(
            &compressed,
            Some(payload.len()),
            ObjectClass::Dict,
            Some(&dict)
        ),
        Err(AtlasFormatError::ZstdInvalidDict(_))
    ));
    // Wrong expected dict_id rejected
    assert!(matches!(
        ZstdDict::from_verified_bytes(dict.bytes().to_vec(), dict.dict_id().wrapping_add(1)),
        Err(AtlasFormatError::ZstdDictIdMismatch { .. })
    ));

    // Blob hash verification runs before zstd decode
    let blob_wire = compress_blob(b"hello vocab", 3, ObjectClass::MetaBlob).unwrap();
    let mut wrong_hash = *blake3::hash(&blob_wire).as_bytes();
    wrong_hash[0] ^= 0xff;
    assert_eq!(
        decode_verified_blob(&blob_wire, &wrong_hash, Some(11), ObjectClass::MetaBlob),
        Err(AtlasFormatError::BlobHashMismatch)
    );
}

#[test]
fn shard_framing_and_overflow_stub_enforce_all_bounds() {
    // Reject unsorted / duplicate keys
    assert!(matches!(
        encode_sorted_records(
            [
                ShardRecord {
                    key: b"b",
                    kind: RecordKind::Inline,
                    body: b"{}"
                },
                ShardRecord {
                    key: b"a",
                    kind: RecordKind::Inline,
                    body: b"{}"
                },
            ],
            None,
        ),
        Err(AtlasFormatError::InvalidFraming(_))
    ));
    assert!(matches!(
        encode_sorted_records(
            [
                ShardRecord {
                    key: b"a",
                    kind: RecordKind::Inline,
                    body: b"{}"
                },
                ShardRecord {
                    key: b"a",
                    kind: RecordKind::Inline,
                    body: b"{}"
                },
            ],
            None,
        ),
        Err(AtlasFormatError::InvalidFraming(_))
    ));

    // Reject trailing garbage byte and invalid record_kind
    let mut good = encode_sorted_records(
        [ShardRecord {
            key: b"k1",
            kind: RecordKind::Inline,
            body: b"{}",
        }],
        None,
    )
    .unwrap();
    assert_eq!(parse_shard_records(&good, None).unwrap().len(), 1);
    let mut bad_kind = good.clone();
    bad_kind[4] = 2;
    assert!(matches!(
        parse_shard_records(&bad_kind, None),
        Err(AtlasFormatError::InvalidFraming(_))
    ));
    good.push(0x00);
    assert!(matches!(
        parse_shard_records(&good, None),
        Err(AtlasFormatError::InvalidFraming(_))
    ));

    // Overflow stub XOR (including presence-sensitive null fields) & cap checks
    let h = "a".repeat(64);
    let both = format!(r#"{{"b":"{h}","p":["{h}"],"n":100}}"#);
    assert!(matches!(
        parse_overflow_stub(both.as_bytes()),
        Err(AtlasFormatError::InvalidOverflowStub(_))
    ));
    let b_and_null_p = format!(r#"{{"b":"{h}","p":null,"n":100}}"#);
    assert!(matches!(
        parse_overflow_stub(b_and_null_p.as_bytes()),
        Err(AtlasFormatError::InvalidOverflowStub(_))
    ));
    let null_b_and_p = format!(r#"{{"b":null,"p":["{h}"],"n":100}}"#);
    assert!(matches!(
        parse_overflow_stub(null_b_and_p.as_bytes()),
        Err(AtlasFormatError::InvalidOverflowStub(_))
    ));
    let neither = br#"{"n":100}"#;
    assert!(matches!(
        parse_overflow_stub(neither),
        Err(AtlasFormatError::InvalidOverflowStub(_))
    ));
    let too_big = format!(r#"{{"b":"{h}","n":{}}}"#, MAX_OVERFLOW_RAW_BYTES + 1);
    assert!(matches!(
        parse_overflow_stub(too_big.as_bytes()),
        Err(AtlasFormatError::InvalidOverflowStub(_))
    ));
    let dup_key = format!(r#"{{"b":"{h}","b":"{h}","n":100}}"#);
    assert!(matches!(
        parse_overflow_stub(dup_key.as_bytes()),
        Err(AtlasFormatError::DuplicateJsonKey(_))
    ));

    // Chunked overflow reassembly round-trip + sum mismatch check
    let p1 = vec![b'x'; 2000];
    let p2 = vec![b'y'; 1500];
    let w1 = compress_blob(&p1, 3, ObjectClass::OverflowPage).unwrap();
    let w2 = compress_blob(&p2, 3, ObjectClass::OverflowPage).unwrap();
    let h1 = *blake3::hash(&w1).as_bytes();
    let h2 = *blake3::hash(&w2).as_bytes();
    let hex1 = hex::encode(h1);
    let hex2 = hex::encode(h2);

    let stub = OverflowStub::Chunked {
        pages: vec![(h1, hex1.clone()), (h2, hex2.clone())],
        raw_bytes: 3500,
    };
    let stub_json = encode_overflow_stub(&stub).unwrap();
    let parsed = parse_overflow_stub(&stub_json).unwrap();
    assert_eq!(parsed, stub);

    let reassembled: Vec<u8> = reassemble_overflow(&parsed, |req| {
        if req == hex1 {
            Ok::<Vec<u8>, AtlasFormatError>(w1.clone())
        } else {
            Ok(w2.clone())
        }
    })
    .unwrap();
    assert_eq!(reassembled, [p1.as_slice(), p2.as_slice()].concat());

    // Declared `n` mismatch fails closed
    let bad_stub = OverflowStub::Chunked {
        pages: vec![(h1, hex1.clone()), (h2, hex2.clone())],
        raw_bytes: 3501,
    };
    let mismatch: Result<Vec<u8>, AtlasFormatError> = reassemble_overflow(&bad_stub, |req| {
        if req == hex1 {
            Ok(w1.clone())
        } else {
            Ok(w2.clone())
        }
    });
    assert!(matches!(
        mismatch,
        Err(AtlasFormatError::InvalidOverflowStub(_))
    ));
}

#[test]
fn dur_ds_binary_codec_dedup_probes_saturation_and_truncation() {
    assert_eq!(ms_to_ds(0), 0);
    assert_eq!(ms_to_ds(49), 0);
    assert_eq!(ms_to_ds(50), 1);
    assert_eq!(ms_to_ds(241_450), 2415);
    assert_eq!(ms_to_ds(9_999_999), DUR_SATURATED_DS);

    let rg = parse_uuid_bytes("11111111-2222-3333-4444-555555555555").unwrap();
    let rel = parse_uuid_bytes("66666666-7777-8888-9999-aaaaaaaaaaaa").unwrap();
    let durs = vec![2400u16, 1800, 3100, 2950];
    let key = DurCellKey::from_durs_ds(&durs).unwrap();
    let key_bytes = key.to_bytes();
    assert_eq!(DurCellKey::from_bytes(&key_bytes).unwrap(), key);

    let e1 = DurEntry {
        rg_uuid: rg,
        rel_uuid: rel,
        medium_pos: 1,
        durs_ds: durs.clone(),
    };
    let e2 = DurEntry {
        rg_uuid: rg,
        rel_uuid: rel,
        medium_pos: 2,
        durs_ds: durs.clone(),
    };
    // Exact duplicate of e1 must dedup while medium_pos=2 stays distinct
    let (body, truncated) = encode_dur_cell(4, vec![e2.clone(), e1.clone(), e1.clone()]).unwrap();
    assert!(!truncated);
    assert_eq!(body.len(), 3 + 2 * (34 + 8));

    let decoded = decode_dur_cell(&key, &body).unwrap();
    assert!(!decoded.truncated);
    assert_eq!(decoded.entries, vec![e1.clone(), e2]);

    // Reserved cell_flags bit rejected
    let mut bad_flags = body.clone();
    bad_flags[2] = 0x02;
    assert!(matches!(
        decode_dur_cell(&key, &bad_flags),
        Err(AtlasFormatError::InvalidDurCell(_))
    ));

    // Truncated flag bit preserved
    let mut trunc_body = body.clone();
    trunc_body[2] = DUR_FLAG_TRUNCATED;
    assert!(decode_dur_cell(&key, &trunc_body).unwrap().truncated);

    // decode_dur_cell rejects medium_pos == 0, unsorted/duplicate entries, and bin mismatch
    let mut zero_mp = body.clone();
    zero_mp[3 + 32] = 0;
    zero_mp[3 + 33] = 0;
    assert!(matches!(
        decode_dur_cell(&key, &zero_mp),
        Err(AtlasFormatError::InvalidDurCell(_))
    ));

    let entry_len = 34 + 4 * 2;
    let mut swapped = body.clone();
    let first_entry = body[3..3 + entry_len].to_vec();
    let second_entry = body[3 + entry_len..3 + 2 * entry_len].to_vec();
    swapped[3..3 + entry_len].copy_from_slice(&second_entry);
    swapped[3 + entry_len..3 + 2 * entry_len].copy_from_slice(&first_entry);
    assert!(matches!(
        decode_dur_cell(&key, &swapped),
        Err(AtlasFormatError::InvalidDurCell(_))
    ));

    let mut dup_entries = body.clone();
    dup_entries[3 + entry_len..3 + 2 * entry_len].copy_from_slice(&first_entry);
    assert!(matches!(
        decode_dur_cell(&key, &dup_entries),
        Err(AtlasFormatError::InvalidDurCell(_))
    ));

    let wrong_key = DurCellKey {
        tc: 4,
        bins: [key.bins[0] + 1, key.bins[1], key.bins[2], key.bins[3]],
    };
    assert!(matches!(
        decode_dur_cell(&wrong_key, &body),
        Err(AtlasFormatError::InvalidDurCell(_))
    ));

    // Stage 3a neighboring-bin probe crosses 300-ds boundary cleanly and enforces <= 16-cell cap
    let boundary_q = [2995u16, 1800, 3100, 2950];
    let probes = probe_cells_stage3a(&boundary_q, DEFAULT_TOL_DS).unwrap();
    assert!(probes.iter().any(|k| k.bins[0] == 9));
    assert!(probes.iter().any(|k| k.bins[0] == 10));
    let max_tol_probes = probe_cells_stage3a(&[450, 450, 450, 450], 150).unwrap();
    assert!(max_tol_probes.len() <= 16);
    assert!(matches!(
        probe_cells_stage3a(&[450, 450, 450, 450], 151),
        Err(AtlasFormatError::InvalidDurCell(_))
    ));

    // Saturated 65535 tracks never auto-attach on their own
    let sat_durs = vec![DUR_SATURATED_DS; 4];
    let sat_entry = DurEntry {
        rg_uuid: rg,
        rel_uuid: rel,
        medium_pos: 1,
        durs_ds: sat_durs.clone(),
    };
    let sat_score = match_entry_stage3a(&sat_durs, &sat_entry, DEFAULT_TOL_DS).unwrap();
    assert!(!sat_score.can_auto_attach());

    // Stage 3b recovers +1.8% pitch-drifted folder cleanly
    let drifted: Vec<u16> = durs
        .iter()
        .map(|&d| (f64::from(d) / 1.018).round() as u16)
        .collect();
    assert!(match_entry_stage3a(&drifted, &e1, DEFAULT_TOL_DS).is_none());
    let probes_3b = probe_cells_stage3b(&drifted).unwrap();
    assert!(probes_3b.contains(&key));
    let score_3b = match_entry_stage3b(&drifted, &e1, DEFAULT_TOL_DS).unwrap();
    assert!(score_3b.can_auto_attach());
    assert!((score_3b.pitch_ratio.unwrap() - 1.018).abs() < 0.002);
}

#[test]
fn normalizers_match_frozen_spec() {
    // The DiscID of the bytes 0 to 19
    let vec_discid = "AAECAwQFBgcICQoLDA0ODxAREhM-";
    let sha1 = decode_discid(vec_discid).unwrap();
    assert!(sha1.iter().copied().eq(0..20));
    assert_eq!(encode_discid(&sha1), vec_discid);
    // Reject wrong length, missing '-', invalid char, non-zero trailing pad bits
    assert!(decode_discid("short").is_err());
    assert!(decode_discid("AAECAwQFBgcICQoLDA0ODxAREhM=").is_err());
    // 'N' = 13 (low 2 bits = 01 != 0)
    assert!(decode_discid("AAECAwQFBgcICQoLDA0ODxAREhN-").is_err());
    assert!(decode_discid("AAECAwQFBgcICQoLDA0ODxAREh+-").is_err());

    // Barcode normalization
    assert_eq!(
        normalize_barcode("0-012345-678905"),
        Some("012345678905".into())
    );
    assert_eq!(
        normalize_barcode("5012345678900"),
        Some("5012345678900".into())
    );
    assert_eq!(normalize_barcode("1234567"), None);
    assert_eq!(normalize_barcode("123456789012345"), None);
    assert_eq!(barcode_title_hash("Example Album").unwrap().len(), 8);

    // Unicode NFKC + full casefold + L/N filter + pre-punctuation stripping
    assert_eq!(norm_unicode("Straße ﬁnale!"), "strasse finale");
    assert_eq!(
        norm_unicode("E\u{0301}tude — No. 1"),
        norm_unicode("Étude No 1")
    );
    // Version-sensitive Unicode 16.0.0 vectors:
    // Added in Unicode 16.0.0 -> recognized as Letter (L) and casefolded.
    assert_eq!(norm_unicode("\u{10D50}"), "\u{10D70}");
    assert_eq!(norm_unicode("\u{1C89}"), "\u{1C8A}");
    // Added in Unicode 17.0.0 (Tai Yo Letter Low Ko) -> unassigned in 16.0.0.
    assert_eq!(norm_unicode("\u{1E6C0}"), "");
    assert_eq!(
        strip_trailing_parentheticals("Suite One (Deluxe Edition) [Remastered]"),
        "Suite One"
    );
    assert_eq!(
        strip_subtitle("Suite One: Part Two (2020 Remaster)"),
        "Suite One"
    );
    assert_eq!(strip_subtitle("Nocturne - Extended Cut"), "Nocturne");
    assert_eq!(strip_subtitle("Side A / Side B"), "Side A");

    let keys = title_index_keys("Invented Band", "Suite One: Part Two (Deluxe)");
    assert_eq!(keys.len(), 3);
    assert_eq!(
        keys[0],
        b"invented band\x1fsuite one part two deluxe".to_vec()
    );
    assert_eq!(keys[1], b"invented band\x1fsuite one part two".to_vec());
    assert_eq!(keys[2], b"invented band\x1fsuite one".to_vec());

    // Client-side trailing ep/lp/single fallback
    assert_eq!(
        strip_trailing_release_type("night skies ep"),
        Some("night skies")
    );
    assert_eq!(strip_trailing_release_type("ep"), None);
    let qkeys = title_query_keys("Invented Band", "Night Skies EP (Remastered)");
    assert!(
        qkeys
            .iter()
            .any(|(k, tier)| k == b"invented band\x1fnight skies"
                && *tier == TitleMatchTier::TrailingTypeStripped)
    );

    // Multi-byte UTF-8 boundary clamping <= 512 / <= 511 -> total key <= 1024
    let long_artist = "é".repeat(400); // 800 bytes
    let long_title = "日".repeat(300); // 900 bytes
    let clamped = build_title_key(&long_artist, &long_title).unwrap();
    assert!(clamped.len() <= 1024);
    let sep = clamped.iter().position(|&b| b == 0x1F).unwrap();
    assert!(sep <= 512);
    assert!(clamped.len() - sep - 1 <= 511);
    assert!(std::str::from_utf8(&clamped).is_ok());

    // Outbound URL allowlist
    assert!(is_allowlisted_outbound_url(
        "bandcamp",
        "https://example.bandcamp.com/album/test"
    ));
    assert!(!is_allowlisted_outbound_url(
        "bandcamp",
        "http://example.bandcamp.com/album/test"
    ));
    assert!(!is_allowlisted_outbound_url(
        "bandcamp",
        "https://evilbandcamp.com/album/test"
    ));
}

/// The table in the specification has the artists that the code knows, and no others.
#[test]
fn special_purpose_artists_are_those_of_the_specification() {
    let spec = include_str!("../../../docs/HUB-SPEC.md");
    let table = spec
        .split_once("**Special-purpose artists** are")
        .and_then(|(_, rest)| rest.split_once("A key is a special-purpose artist"))
        .map_or("", |(table, _)| table);
    let mut listed: Vec<&str> = table
        .lines()
        .filter_map(|line| line.strip_prefix("| `")?.split('`').next())
        .collect();
    let mut known = SPECIAL_PURPOSE_MB_ARTISTS.to_vec();
    listed.sort_unstable();
    known.sort_unstable();
    assert_eq!(listed.len(), 12);
    assert_eq!(known, listed);
    for artist in listed {
        for key in [
            artist.to_owned(),
            format!("a:{artist}"),
            format!("ma:{artist}"),
        ] {
            assert!(is_special_purpose_mb_artist(&key), "{key}");
        }
    }
    assert!(!is_special_purpose_mb_artist(
        "11111111-2222-3333-4444-555555555555"
    ));

    for artist in [DISCOGS_VARIOUS, DISCOGS_UNKNOWN_ARTIST, DISCOGS_NO_ARTIST] {
        assert!(is_special_purpose_discogs_artist(artist));
    }
    assert!(!is_special_purpose_discogs_artist(99999));
}

#[test]
fn manifest_duplicate_keys_canonical_ns_and_signed_control_json() {
    // Duplicate key rejected recursively
    let dup = br#"{"a":1,"nested":[{"x":1,"x":2}]}"#;
    assert!(matches!(
        parse_strict_json::<serde_json::Value>(dup, 32),
        Err(AtlasFormatError::DuplicateJsonKey(_))
    ));

    // Canonical namespace ID validation
    assert_eq!(parse_canonical_ns_id("1"), Ok(1));
    assert_eq!(parse_canonical_ns_id("32"), Ok(32));
    assert!(parse_canonical_ns_id("0").is_err());
    assert!(parse_canonical_ns_id("01").is_err());
    assert!(parse_canonical_ns_id("+1").is_err());
    assert!(parse_canonical_ns_id(" 1").is_err());
    assert!(validate_generation_id("2026-12").is_ok());
    assert!(validate_generation_id("2026-12-2").is_ok());
    assert!(validate_generation_id("2026-12-0").is_err());
    assert!(validate_blake3_hex(&"f".repeat(64)).is_ok());

    // Non-canonical "01" in manifest rejected
    let zero_root = "0".repeat(64);
    let bad_ns_manifest = format!(
        r#"{{"schema_version":1,"generation_id":"2026-12","unicode_version":"16.0.0",
        "created_at_unix":1796083200,"namespaces":{{"01":{{"n_shards":4,"depth":2,
        "merkle_root":"{zero_root}","dict":null,"optional":false}}}},"blobs":{{}},
        "changed_in_gen":null}}"#
    );
    assert!(matches!(
        Manifest::from_json_bytes(bad_ns_manifest.as_bytes()),
        Err(AtlasFormatError::InvalidNamespaceKey(_))
    ));

    // Unknown required namespace rejected; unknown optional namespace accepted
    let unknown_req = format!(
        r#"{{"schema_version":1,"generation_id":"2026-12","unicode_version":"16.0.0",
        "created_at_unix":1796083200,"namespaces":{{"99":{{"n_shards":4,"depth":2,
        "merkle_root":"{zero_root}","dict":null}}}},"blobs":{{}},"changed_in_gen":null}}"#
    );
    assert_eq!(
        Manifest::from_json_bytes(unknown_req.as_bytes()),
        Err(AtlasFormatError::UnknownRequiredNamespace(99))
    );

    let unknown_opt = format!(
        r#"{{"schema_version":1,"generation_id":"2026-12","unicode_version":"16.0.0",
        "created_at_unix":1796083200,"namespaces":{{"99":{{"n_shards":4,"depth":2,
        "merkle_root":"{zero_root}","dict":null,"optional":true}}}},"blobs":{{}},
        "changed_in_gen":null}}"#
    );
    let parsed_opt = Manifest::from_json_bytes(unknown_opt.as_bytes()).unwrap();
    assert!(parsed_opt.known_namespaces().is_empty());

    // SignedJson 2-of-3 Ed25519 latest.json + dual-quorum root rotation
    let sk1 = SigningKey::from_bytes(&[1u8; 32]);
    let sk2 = SigningKey::from_bytes(&[2u8; 32]);
    let sk3 = SigningKey::from_bytes(&[3u8; 32]);
    let make_entry = |sk: &SigningKey| -> RootKeyEntry {
        let pk = sk.verifying_key().to_bytes();
        RootKeyEntry {
            key_id: compute_key_id(&pk),
            pubkey_b64: encode_strict_base64(&pk),
        }
    };
    let root_v1 = RootPayload {
        root_version: 1,
        root_threshold: 2,
        root_keys: vec![make_entry(&sk1), make_entry(&sk2), make_entry(&sk3)],
        published_at_unix: 1_796_083_200,
        expires_at_unix: 1_827_619_200,
        min_pointer_seq: 1,
    };

    let latest = LatestPayload {
        pointer_seq: 42,
        generation_id: "2026-12".into(),
        manifest_blake3: "a".repeat(64),
        published_at_unix: 1_796_083_200,
        expires_at_unix: 1_799_971_200,
        min_client_schema: 1,
    };
    let latest_bytes = serde_json::to_vec(&latest).unwrap();
    let mut h = blake3::Hasher::new();
    h.update(LATEST_DOMAIN);
    h.update(&latest_bytes);
    let digest = *h.finalize().as_bytes();
    let sign_with = |sk: &SigningKey, d: &[u8; 32]| -> SignatureEntry {
        let sig = sk.sign(d);
        SignatureEntry {
            key_id: compute_key_id(&sk.verifying_key().to_bytes()),
            sig_b64: encode_strict_base64(&sig.to_bytes()),
        }
    };
    let env = SignedJson {
        payload_b64: encode_strict_base64(&latest_bytes),
        signatures: vec![sign_with(&sk1, &digest), sign_with(&sk2, &digest)],
    };
    let env_bytes = serde_json::to_vec(&env).unwrap();
    assert_eq!(verify_signed_latest(&env_bytes, &root_v1).unwrap(), latest);

    // Duplicate key_id in signatures rejected
    let dup_sig_env = SignedJson {
        payload_b64: encode_strict_base64(&latest_bytes),
        signatures: vec![sign_with(&sk1, &digest), sign_with(&sk1, &digest)],
    };
    assert!(matches!(
        verify_signed_latest(&serde_json::to_vec(&dup_sig_env).unwrap(), &root_v1),
        Err(AtlasFormatError::InvalidSignature(_))
    ));

    // Dual-quorum root rotation v1 -> v2
    let sk4 = SigningKey::from_bytes(&[4u8; 32]);
    let sk5 = SigningKey::from_bytes(&[5u8; 32]);
    let root_v2 = RootPayload {
        root_version: 2,
        root_threshold: 2,
        root_keys: vec![make_entry(&sk4), make_entry(&sk5)],
        published_at_unix: 1_800_000_000,
        expires_at_unix: 1_831_536_000,
        min_pointer_seq: 42,
    };
    let root_v2_bytes = serde_json::to_vec(&root_v2).unwrap();
    let mut rh = blake3::Hasher::new();
    rh.update(ROOT_DOMAIN);
    rh.update(&root_v2_bytes);
    let rdigest = *rh.finalize().as_bytes();
    let rot_env = SignedJson {
        payload_b64: encode_strict_base64(&root_v2_bytes),
        signatures: vec![
            sign_with(&sk1, &rdigest),
            sign_with(&sk2, &rdigest),
            sign_with(&sk4, &rdigest),
            sign_with(&sk5, &rdigest),
        ],
    };
    let (verified_v2, _, _) =
        verify_signed_root(&serde_json::to_vec(&rot_env).unwrap(), Some(&root_v1)).unwrap();
    assert_eq!(verified_v2, root_v2);

    // CorpusCensus headroom gate
    let mut census = CorpusCensus {
        max_key_bytes_untruncated: 773,
        max_title_candidates_untruncated: 5_644,
        max_credits_untruncated: 5_971,
        max_tracks_untruncated: 1_391,
        max_dur_cell_entries_untruncated: 2_722,
        max_urls_untruncated: 32,
        max_string_bytes_untruncated: 8_000,
        max_url_bytes_untruncated: 512,
        max_records_per_shard: 2_048,
        max_shard_wire_bytes: 120_014,
        max_shard_raw_bytes: 144_940,
        max_overflow_raw_bytes: 500_000,
        max_overflow_pages: 1,
        ..CorpusCensus::default()
    };
    assert!(census.check_headroom_gate().is_ok());
    census.max_key_bytes_untruncated = 1_025; // > 50% of 2048
    assert!(matches!(
        census.check_headroom_gate(),
        Err(AtlasFormatError::CensusGateFailed(_))
    ));

    // Manifest known_namespaces helper check
    let mut ns_map = BTreeMap::new();
    ns_map.insert(
        "1".to_string(),
        NamespaceMeta {
            n_shards: 4,
            depth: 2,
            merkle_root: zero_root,
            dict: None,
            optional: false,
        },
    );
    let mut m = Manifest {
        schema_version: 1,
        generation_id: "2026-12".into(),
        unicode_version: "16.0.0".into(),
        created_at_unix: 1_796_083_200,
        namespaces: ns_map,
        blobs: BTreeMap::new(),
        changed_in_gen: None,
    };
    assert!(m.validate().is_ok());
    assert_eq!(m.known_namespaces().len(), 1);

    // Exact Unicode 16.0.0 manifest version enforcement
    m.unicode_version = "17.0.0".into();
    assert!(matches!(
        m.validate(),
        Err(AtlasFormatError::InvalidManifest(_))
    ));
    m.unicode_version = "15.1.0".into();
    assert!(matches!(
        m.validate(),
        Err(AtlasFormatError::InvalidManifest(_))
    ));
}

#[test]
fn namespace_record_validator_enforces_schema_caps_urls_and_no_recursive_stubs() {
    let h = "a".repeat(64);
    let recursive_stub = format!(r#"{{"b":"{h}","n":100}}"#);
    assert!(matches!(
        validate_namespace_record(NamespaceId::Albums, recursive_stub.as_bytes()),
        Err(AtlasFormatError::InvalidOverflowStub(_))
    ));
    let recursive_chunked = format!(r#"{{"p":["{h}"],"n":100}}"#);
    assert!(matches!(
        validate_namespace_record(NamespaceId::People, recursive_chunked.as_bytes()),
        Err(AtlasFormatError::InvalidOverflowStub(_))
    ));

    // Unknown field rejected by deny_unknown_fields
    assert!(matches!(
        validate_namespace_record(NamespaceId::Albums, br#"{"k":"mb","t":"X","rogue":1}"#),
        Err(AtlasFormatError::InvalidJson(_))
    ));

    // Overlong string (> MAX_STRING_BYTES_PARSE) rejected
    let huge = "x".repeat(MAX_STRING_BYTES_PARSE + 1);
    let overlong_str = format!(r#"{{"k":"mb","t":"{huge}"}}"#);
    assert!(matches!(
        validate_namespace_record(NamespaceId::Albums, overlong_str.as_bytes()),
        Err(AtlasFormatError::InvalidJson(_))
    ));

    // Disallowed outbound URL rejected on albums and people
    let bad_url = br#"{"k":"mb","t":"X","urls":[{"k":"bandcamp","u":"http://evil.example/"}]}"#;
    assert!(matches!(
        validate_namespace_record(NamespaceId::Albums, bad_url),
        Err(AtlasFormatError::InvalidJson(_))
    ));
    let bad_person_url =
        br#"{"n":"Artist","urls":[{"k":"wikidata","u":"https://evilwikidata.org/Q1"}]}"#;
    assert!(matches!(
        validate_namespace_record(NamespaceId::People, bad_person_url),
        Err(AtlasFormatError::InvalidJson(_))
    ));

    // Too many URLs (> MAX_URLS_PARSE) rejected
    let urls: Vec<serde_json::Value> = (0..=MAX_URLS_PARSE)
        .map(|i| {
            serde_json::json!({
                "k": "wikidata",
                "u": format!("https://www.wikidata.org/wiki/Q{i}")
            })
        })
        .collect();
    let too_many_urls = serde_json::to_vec(&serde_json::json!({
        "k": "mb",
        "t": "Many URLs",
        "urls": urls
    }))
    .unwrap();
    assert!(matches!(
        validate_namespace_record(NamespaceId::Albums, &too_many_urls),
        Err(AtlasFormatError::InvalidJson(_))
    ));

    // Too many title candidates (> MAX_TITLE_CANDIDATES_PARSE) rejected
    let cands: Vec<serde_json::Value> = (0..=MAX_TITLE_CANDIDATES_PARSE)
        .map(|i| serde_json::json!({"id": format!("m:{i}")}))
        .collect();
    let too_many_cands = serde_json::to_vec(&serde_json::json!({"c": cands})).unwrap();
    assert!(matches!(
        validate_namespace_record(NamespaceId::IdTitle, &too_many_cands),
        Err(AtlasFormatError::InvalidJson(_))
    ));

    // Overlay URL validation: Muziekweb mw_url and Wiki tasl.url require HTTPS allowlisted hosts
    let ok_mw = br#"{"mw_id":"JK1","mw_url":"https://www.muziekweb.nl/Link/JK1/"}"#;
    validate_namespace_record(NamespaceId::Layer2Muziekweb, ok_mw).unwrap();
    let bad_mw_http = br#"{"mw_id":"JK1","mw_url":"http://www.muziekweb.nl/Link/JK1/"}"#;
    assert!(matches!(
        validate_namespace_record(NamespaceId::Layer2Muziekweb, bad_mw_http),
        Err(AtlasFormatError::InvalidJson(_))
    ));
    let bad_mw_host = br#"{"mw_id":"JK1","mw_url":"https://evil.example/Link/JK1/"}"#;
    assert!(matches!(
        validate_namespace_record(NamespaceId::Layer2Muziekweb, bad_mw_host),
        Err(AtlasFormatError::InvalidJson(_))
    ));
    let bad_wiki_url = serde_json::to_vec(&serde_json::json!({
        "tasl": {
            "title": "T",
            "url": "http://evil.example/w",
            "rev_id": 1,
            "date_modified": "2026-12-01T00:00:00Z",
            "license_id": "CC-BY-SA-4.0"
        }
    }))
    .unwrap();
    assert!(matches!(
        validate_namespace_record(NamespaceId::Layer3Wiki, &bad_wiki_url),
        Err(AtlasFormatError::InvalidJson(_))
    ));

    // Namespace 2 (album_extra) is reserved/deprecated and always rejected
    let err = validate_namespace_record(NamespaceId::AlbumExtra, br#"{"pc":[]}"#).unwrap_err();
    assert!(
        matches!(&err, AtlasFormatError::InvalidJson(msg) if msg.contains("reserved/deprecated")),
        "unexpected error: {err:?}"
    );
}

#[test]
fn dur_ds_supports_tc3_candidate_only_and_rejects_nonzero_b3() {
    let rg = parse_uuid_bytes("11111111-2222-3333-4444-555555555555").unwrap();
    let rel = parse_uuid_bytes("66666666-7777-8888-9999-aaaaaaaaaaaa").unwrap();
    let durs3 = vec![2400u16, 1800, 3100];

    let key3 = DurCellKey::from_durs_ds(&durs3).unwrap();
    assert_eq!(key3.tc, 3);
    assert_eq!(key3.bins[3], 0);
    let key3_bytes = key3.to_bytes();
    assert_eq!(DurCellKey::from_bytes(&key3_bytes).unwrap(), key3);

    // Non-zero b3 MUST be rejected for tc == 3 in both from_bytes and decode_dur_cell.
    let mut bad_key3_bytes = key3_bytes;
    bad_key3_bytes[8] = 1;
    assert!(matches!(
        DurCellKey::from_bytes(&bad_key3_bytes),
        Err(AtlasFormatError::InvalidDurCell(_))
    ));

    let entry3 = DurEntry {
        rg_uuid: rg,
        rel_uuid: rel,
        medium_pos: 1,
        durs_ds: durs3.clone(),
    };
    let (body3, trunc3) = encode_dur_cell(3, vec![entry3.clone()]).unwrap();
    assert!(!trunc3);
    let decoded3 = decode_dur_cell(&key3, &body3).unwrap();
    assert_eq!(decoded3.tc, 3);
    assert_eq!(decoded3.entries, vec![entry3.clone()]);

    let bad_key3 = DurCellKey {
        tc: 3,
        bins: [key3.bins[0], key3.bins[1], key3.bins[2], 1],
    };
    assert!(matches!(
        decode_dur_cell(&bad_key3, &body3),
        Err(AtlasFormatError::InvalidDurCell(_))
    ));

    // tc == 2 still rejected
    assert!(DurCellKey::from_durs_ds(&[2400, 1800]).is_err());

    // Stage 3a probe for tc == 3 generates at most 2^3 = 8 cells, all with b3 == 0.
    let boundary_q3 = [2995u16, 2995, 2995];
    let probes3 = probe_cells_stage3a(&boundary_q3, 150).unwrap();
    assert!(probes3.len() <= 8);
    assert!(probes3.iter().all(|k| k.tc == 3 && k.bins[3] == 0));

    // Stage 3a & 3b match tc == 3, but can_auto_attach() is ALWAYS false (candidate-only!).
    let score3a = match_entry_stage3a(&durs3, &entry3, DEFAULT_TOL_DS).unwrap();
    assert!(!score3a.can_auto_attach());
    let score3b = match_entry_stage3b(&durs3, &entry3, DEFAULT_TOL_DS).unwrap();
    assert!(!score3b.can_auto_attach());

    // Even with 1 saturated track + 2 non-saturated tracks (tc == 3), can_auto_attach() is false!
    let sat3 = vec![DUR_SATURATED_DS, 1800, 3100];
    let sat3_entry = DurEntry {
        rg_uuid: rg,
        rel_uuid: rel,
        medium_pos: 1,
        durs_ds: sat3.clone(),
    };
    let sat3_score = match_entry_stage3a(&sat3, &sat3_entry, DEFAULT_TOL_DS).unwrap();
    assert!(!sat3_score.can_auto_attach());
}

#[test]
fn album_record_credit_part_and_derived_link_strict_validation() {
    let valid_album = serde_json::json!({
        "k": "mb",
        "t": "Validated Album",
        "mb_p": {
            "R": ["producer"],
            "a": ["11111111-2222-3333-4444-555555555555"],
            "c": {"p": [[0, [0]]]},
            "cr": {"p": [[0]]},
            "format_version": 1,
            "l": [[["trackone", 0]]],
            "norm_version": 1,
            "p": [["11111111-2222-3333-4444-555555555555", "Alex Mercer", []]],
            "r": [[0, {"p": [[0]]}]],
            "rr": [{"p": [[0]]}]
        },
        "dc_p": {
            "R": ["Producer"],
            "a": ["10"],
            "e": [[0, 0, 2]],
            "format_version": 1,
            "norm_version": 1,
            "p": [["10", "Alex Mercer", []]],
            "s": [{"p": [[0, [0]]]}],
            "sr": [{"p": [[0]]}],
            "t": [["trackone"]]
        },
        "dl": {"tier": "exact_title_tracks", "dc_id": "dm:42"}
    });
    let valid_bytes = serde_json::to_vec(&valid_album).unwrap();
    validate_namespace_record(NamespaceId::Albums, &valid_bytes).unwrap();

    // Bad format_version rejected
    let mut bad_ver = valid_album.clone();
    bad_ver["dc_p"]["format_version"] = serde_json::json!(2);
    assert!(
        validate_namespace_record(NamespaceId::Albums, &serde_json::to_vec(&bad_ver).unwrap())
            .is_err()
    );

    // Bad norm_version rejected
    let mut bad_norm = valid_album.clone();
    bad_norm["mb_p"]["norm_version"] = serde_json::json!(2);
    assert!(
        validate_namespace_record(NamespaceId::Albums, &serde_json::to_vec(&bad_norm).unwrap())
            .is_err()
    );

    // Empty role index list rejected
    let mut empty_r = valid_album.clone();
    empty_r["dc_p"]["sr"] = serde_json::json!([{"p": [[]]}]);
    assert!(
        validate_namespace_record(NamespaceId::Albums, &serde_json::to_vec(&empty_r).unwrap())
            .is_err()
    );

    // Out-of-range person index rejected
    let mut bad_p_idx = valid_album.clone();
    bad_p_idx["mb_p"]["c"] = serde_json::json!({"p": [[5, [0]]]});
    assert!(
        validate_namespace_record(
            NamespaceId::Albums,
            &serde_json::to_vec(&bad_p_idx).unwrap()
        )
        .is_err()
    );

    // Out-of-range track place rejected
    let mut bad_place = valid_album.clone();
    bad_place["dc_p"]["s"] = serde_json::json!([{"p": [[0, [9]]]}]);
    assert!(
        validate_namespace_record(
            NamespaceId::Albums,
            &serde_json::to_vec(&bad_place).unwrap()
        )
        .is_err()
    );

    // Out-of-range R index rejected
    let mut bad_r_idx = valid_album.clone();
    bad_r_idx["mb_p"]["cr"] = serde_json::json!({"p": [[3]]});
    assert!(
        validate_namespace_record(
            NamespaceId::Albums,
            &serde_json::to_vec(&bad_r_idx).unwrap()
        )
        .is_err()
    );

    // Unsorted p keys rejected
    let mut unsorted_p = valid_album.clone();
    unsorted_p["dc_p"]["p"] = serde_json::json!([["20", "B", []], ["10", "A", []]]);
    assert!(
        validate_namespace_record(
            NamespaceId::Albums,
            &serde_json::to_vec(&unsorted_p).unwrap()
        )
        .is_err()
    );

    // Invalid derived link dc_id rejected
    let mut bad_dl = valid_album.clone();
    bad_dl["dl"] = serde_json::json!({"tier": "exact_title_tracks", "dc_id": "m:123"});
    assert!(
        validate_namespace_record(NamespaceId::Albums, &serde_json::to_vec(&bad_dl).unwrap())
            .is_err()
    );

    // Repeated normalized title in Discogs `dc_p.t[i]` rejected (§12), while
    // repeated normalized title in MusicBrainz `mb_p.l[i]` is valid!
    let mut mb_rep_title = valid_album.clone();
    mb_rep_title["mb_p"]["l"] = serde_json::json!([[["trackone", 0], ["trackone", 1]]]);
    validate_namespace_record(
        NamespaceId::Albums,
        &serde_json::to_vec(&mb_rep_title).unwrap(),
    )
    .unwrap();

    let mut dc_rep_title = valid_album.clone();
    dc_rep_title["dc_p"]["t"] = serde_json::json!([["trackone", "tracktwo", "trackone"]]);
    assert!(
        validate_namespace_record(
            NamespaceId::Albums,
            &serde_json::to_vec(&dc_rep_title).unwrap()
        )
        .is_err()
    );

    // Valid `ei`/`en` delta-coded release IDs accepted
    let mut valid_ei = valid_album.clone();
    valid_ei["dc_p"]["ei"] = serde_json::json!([[10, 5]]);
    valid_ei["dc_p"]["en"] = serde_json::json!([20, 1]);
    validate_namespace_record(NamespaceId::Albums, &serde_json::to_vec(&valid_ei).unwrap())
        .unwrap();

    // Duplicate decoded release ID across two `ei` rows (`[[1], [1]]`) rejected
    let mut dup_ei_rows = valid_album.clone();
    dup_ei_rows["dc_p"]["s"] = serde_json::json!([{"p": [[0, [0]]]}, {"p": [[0, null]]}]);
    dup_ei_rows["dc_p"]["sr"] = serde_json::json!([{"p": [[0]]}, {"p": [[0]]}]);
    dup_ei_rows["dc_p"]["e"] = serde_json::json!([[0, 0, 1], [0, 1, 1]]);
    dup_ei_rows["dc_p"]["ei"] = serde_json::json!([[1], [1]]);
    dup_ei_rows["dc_p"]["en"] = serde_json::json!([]);
    assert!(
        validate_namespace_record(
            NamespaceId::Albums,
            &serde_json::to_vec(&dup_ei_rows).unwrap()
        )
        .is_err()
    );

    // Duplicate decoded release ID across `ei` and `en` (`ei=[[1]], en=[1]`) rejected
    let mut dup_ei_en = valid_album.clone();
    dup_ei_en["dc_p"]["e"] = serde_json::json!([[0, 0, 1]]);
    dup_ei_en["dc_p"]["ei"] = serde_json::json!([[1]]);
    dup_ei_en["dc_p"]["en"] = serde_json::json!([1]);
    assert!(
        validate_namespace_record(
            NamespaceId::Albums,
            &serde_json::to_vec(&dup_ei_en).unwrap()
        )
        .is_err()
    );

    // Signed i64 overflow in `ei` (`[9223372036854775807, 1]`) rejected
    let mut overflow_ei = valid_album.clone();
    overflow_ei["dc_p"]["ei"] = serde_json::json!([[9_223_372_036_854_775_807_i64, 1]]);
    overflow_ei["dc_p"]["en"] = serde_json::json!([]);
    assert!(
        validate_namespace_record(
            NamespaceId::Albums,
            &serde_json::to_vec(&overflow_ei).unwrap()
        )
        .is_err()
    );

    // Signed i64 overflow in `en` rejected
    let mut overflow_en = valid_album;
    overflow_en["dc_p"]["ei"] = serde_json::json!([[1, 1]]);
    overflow_en["dc_p"]["en"] = serde_json::json!([9_223_372_036_854_775_807_i64, 1]);
    assert!(
        validate_namespace_record(
            NamespaceId::Albums,
            &serde_json::to_vec(&overflow_en).unwrap()
        )
        .is_err()
    );
}

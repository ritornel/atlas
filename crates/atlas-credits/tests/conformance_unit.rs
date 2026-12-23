//! Unit tests for the rules of `HUB-SPEC.md`. Every name in them is invented.

use std::error::Error;

use atlas_credits::normalise::{clean_discogs_spelling, normalise_title, plain};
use atlas_credits::people_dc::derive_people_dc;
use atlas_credits::positions::{normalise_position, resolve_track_pos};
use atlas_credits::roles::{
    RoleClass, classify_discogs_role, classify_mb_relation, format_mb_role_string,
    split_discogs_role_text, split_mb_attributes,
};
use atlas_credits::{
    BuildError, BuildOptions, CrosswalkArtistRow, DiscogsCreditRow, DiscogsReleaseRow,
    DiscogsSelector, DiscogsTrackRow, MbCreditNameRow, MbGroupRow, MbPerformanceRow,
    MbRecordingRelRow, MbReleaseRelRow, MbReleaseRow, MbTrackRow, MbWorkRelRow, SourceTables,
    WikidataPair, build_discogs_part, build_mb_part, encode_compact_json, validate_edition_counts,
};
use base64::Engine;

#[test]
fn normalise_section_4_and_unicode_16() {
    let cases: &[(&str, &str)] = &[
        ("", ""),
        ("Paper Kite", "paperkite"),
        ("The Paper Kite", "paperkite"),
        ("The", "the"),
        ("Paper Kite (2)", "paperkite"),
        ("Paper Kite (\u{0662})", "paperkite"),
        ("Paper Kite feat. Somebody", "paperkite"),
        ("Paper\u{001C}ft. Kite", "paper"),
        ("Paper\u{2003}feat. Kite", "paper"),
        ("Paper Kite (Live)", "paperkite|live"),
        ("Paper Kite [Live]", "paperkite|live"),
        ("Paper Kite (Live]", "paperkite|live"),
        ("Paper Kite (Live) (Demo)", "paperkite|live"),
        ("Paper Kite (Demo) (Live)", "paperkite|demo"),
        ("Paper Kite (Live) (Original Mix)", "paperkite|live"),
        ("Paper Kite (Original Mix) (Demo)", "paperkite|demo"),
        ("Paper Kite (Album Version)", "paperkite"),
        ("Paper Kite (2009 Remaster)", "paperkite"),
        ("Paper Kite (Club Mix)", "paperkite|clubmix"),
        (
            "Paper Kite (Re-Mix by Somebody)",
            "paperkite|remixbysomebody",
        ),
        ("Paper (Re\u{2010}mix)", "paper|remix"),
        ("Kite (Club M\u{0130}X)", "kite|clubmix"),
        ("Kite (Club M\u{0131}X)", "kite|clubm\u{0131}x"),
        ("Stra\u{00DF}e (L\u{0130}VE)", "strasse|li\u{0307}ve"),
        (
            "Kite (\u{017F}e\u{017F}\u{017F}ion)",
            "kite|\u{017F}e\u{017F}\u{017F}ion",
        ),
        ("K\u{212A}ite (Outtake)", "kkite|outtake"),
        ("The\u{0345} Kite", "the\u{03B9}kite"),
        ("Kite (Live\u{0345})", "kite|live"),
        ("Paper (Live_2)", "paper"),
        ("Paper (Mix (\u{0662}))", "papermix\u{0662}"),
        (" (Live)", "live"),
        ("Song - Live", "songlive"),
        // Unicode 16.0.0 new letter U+1C89 -> folds to U+1C8A
        ("\u{1C89}ite", "\u{1C8A}ite"),
        ("Paper \u{1C89}ite (Live)", "paper\u{1C8A}ite|live"),
    ];
    assert_eq!(normalise_title(None), "");
    for &(input, expected) in cases {
        assert_eq!(normalise_title(Some(input)), expected, "input={input:?}");
    }
    assert_eq!(plain("Rock & Roll (12)"), "rockandroll");
    assert_eq!(clean_discogs_spelling("Quayman (2)"), "Quayman");
    assert_eq!(clean_discogs_spelling("A (2) (3)"), "A (2)");
    assert_eq!(clean_discogs_spelling(" (2)"), "");
    assert_eq!(clean_discogs_spelling("Foo (\u{0662})"), "Foo (\u{0662})");
}

#[test]
fn track_position_reader_section_13_4() {
    assert_eq!(normalise_position("1.12"), "1-12");
    assert_eq!(normalise_position("1-03"), "1-3");
    assert_eq!(normalise_position("A 01"), "a1");
    assert_eq!(normalise_position("00"), "0");

    let vinyl: Vec<String> = ["", "A1", "A\u{00B2}", "B1", "3a", "3b", "14-1", "14-2"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    assert_eq!(resolve_track_pos("Side A", &vinyl), Some(vec![1, 2]));
    assert_eq!(resolve_track_pos("A1 To B1", &vinyl), Some(vec![1, 2, 3]));
    assert_eq!(resolve_track_pos("3", &vinyl), Some(vec![4, 5]));
    assert_eq!(resolve_track_pos("14", &vinyl), Some(vec![6, 7]));
    assert_eq!(resolve_track_pos("#1", &vinyl), Some(vec![0]));
    assert_eq!(resolve_track_pos("#0", &vinyl), None);
    assert_eq!(resolve_track_pos("#\u{0661}", &vinyl), None);
    assert_eq!(resolve_track_pos("2 to ", &vinyl), None);
    assert_eq!(resolve_track_pos("A1 to B1 to 3a", &vinyl), None);
    assert_eq!(resolve_track_pos("A1-B1", &vinyl), Some(vec![1, 2, 3]));
    assert_eq!(resolve_track_pos("#99, B1", &vinyl), Some(vec![3]));
}

#[test]
fn role_classification_discogs_and_mb() {
    assert_eq!(
        split_discogs_role_text("Producer, Engineer [Mix, Assistant], Bass"),
        vec![
            ("Producer", ""),
            ("Engineer", "Mix, Assistant"),
            ("Bass", ""),
        ]
    );
    // ASCII case only
    assert_eq!(
        classify_discogs_role("PRODUCER", ""),
        Some(RoleClass::Producer)
    );
    assert_eq!(
        classify_discogs_role("Ma\u{017F}tered By", ""),
        Some(RoleClass::Player)
    );
    // Exceptions to the patterns
    assert_eq!(
        classify_discogs_role("Chorus Master", ""),
        Some(RoleClass::Player)
    );
    assert_eq!(
        classify_discogs_role("Choir Master", ""),
        Some(RoleClass::Player)
    );
    assert_eq!(
        classify_discogs_role("Lyricon", ""),
        Some(RoleClass::Player)
    );
    assert_eq!(
        classify_discogs_role("Tape Op", ""),
        Some(RoleClass::Recording)
    );
    assert_eq!(
        classify_discogs_role("Direct Metal Mastering By", ""),
        Some(RoleClass::Pressing)
    );
    assert_eq!(
        classify_discogs_role("Plated By", ""),
        Some(RoleClass::Pressing)
    );
    assert_eq!(
        classify_discogs_role("Mastered By", ""),
        Some(RoleClass::Mastering)
    );
    assert_eq!(classify_discogs_role("Script By", ""), None);
    assert_eq!(classify_discogs_role("Adapted By", ""), None);
    assert_eq!(classify_discogs_role("Text By", ""), None);
    assert_eq!(classify_discogs_role("Translated By", ""), None);
    assert_eq!(classify_discogs_role("Post Production", ""), None);
    assert_eq!(
        classify_discogs_role("Producer", "Post Production"),
        Some(RoleClass::Producer)
    );
    assert_eq!(classify_discogs_role("Costume Designer", ""), None);
    assert_eq!(classify_discogs_role("Director Of Photography", ""), None);
    assert_eq!(classify_discogs_role("Choreography", ""), None);
    assert_eq!(classify_discogs_role("Luthier", ""), None);
    assert_eq!(classify_discogs_role("Instrument Builder", ""), None);

    // MusicBrainz verbatim + executive + §15.2 role string
    assert_eq!(classify_mb_relation("mix-DJ", &[]), Some(RoleClass::Mixing));
    assert_eq!(classify_mb_relation("mix-dj", &[]), None);
    assert_eq!(
        classify_mb_relation("mix", &["executive"]),
        Some(RoleClass::Business)
    );
    assert_eq!(
        classify_mb_relation("chorus master", &[]),
        Some(RoleClass::Player)
    );
    let attrs = split_mb_attributes("guitar||additional|guitar");
    assert_eq!(
        format_mb_role_string("instrument", &attrs),
        "instrument: additional, guitar, guitar"
    );
    assert_eq!(format_mb_role_string("producer", &[]), "producer");
}

#[test]
fn bytes_section_13_10_golden() -> Result<(), Box<dyn Error>> {
    let alpha = concat!(
        "\u{0000}\u{0001}\u{0002}\u{0003}\u{0004}\u{0005}\u{0006}\u{0007}\u{0008}",
        "\t\n\u{000B}\u{000C}\r\u{000E}\u{000F}\u{0010}\u{0011}\u{0012}\u{0013}",
        "\u{0014}\u{0015}\u{0016}\u{0017}\u{0018}\u{0019}\u{001A}\u{001B}\u{001C}",
        "\u{001D}\u{001E}\u{001F}\"\\/\u{007F} \u{00E9}\u{20AC}\u{1F600}\u{2028}",
    );
    let val: serde_json::Value = serde_json::json!({
        "zeta": [0, -1, 10, 9223372036854775807_i64],
        "alpha": alpha,
        "Beta": { "\u{00E9}": 1, "e": 2, "E": 3 },
        "": []
    });
    let expected_b64 = concat!(
        "eyIiOltdLCJCZXRhIjp7IkUiOjMsImUiOjIsIsOpIjoxfSwiYWxwaGEiOiJcdTAwMDBcdTAw",
        "MDFcdTAwMDJcdTAwMDNcdTAwMDRcdTAwMDVcdTAwMDZcdTAwMDdcYlx0XG5cdTAwMGJcZlxy",
        "XHUwMDBlXHUwMDBmXHUwMDEwXHUwMDExXHUwMDEyXHUwMDEzXHUwMDE0XHUwMDE1XHUwMDE2",
        "XHUwMDE3XHUwMDE4XHUwMDE5XHUwMDFhXHUwMDFiXHUwMDFjXHUwMDFkXHUwMDFlXHUwMDFm",
        "XCJcXC9/IMOp4oKs8J+YgOKAqCIsInpldGEiOlswLC0xLDEwLDkyMjMzNzIwMzY4NTQ3NzU4",
        "MDddfQ==",
    );
    let expected = base64::engine::general_purpose::STANDARD.decode(expected_b64)?;
    assert_eq!(encode_compact_json(&val)?, expected);
    Ok(())
}

fn synthetic_tables() -> SourceTables {
    SourceTables {
        discogs_release: vec![
            DiscogsReleaseRow {
                id: "61".into(),
                master_id: "904".into(),
                artist_ids: "77|0".into(),
            },
            DiscogsReleaseRow {
                id: "62".into(),
                master_id: "904".into(),
                artist_ids: "77|6".into(),
            },
            DiscogsReleaseRow {
                id: "63".into(),
                master_id: "904".into(),
                artist_ids: "77".into(),
            },
        ],
        discogs_track: vec![
            DiscogsTrackRow {
                release_id: "61".into(),
                seq: "1".into(),
                position: "1".into(),
                title: "Song One".into(),
            },
            DiscogsTrackRow {
                release_id: "62".into(),
                seq: "1".into(),
                position: "1".into(),
                title: "Song One".into(),
            },
            DiscogsTrackRow {
                release_id: "63".into(),
                seq: "1".into(),
                position: "1".into(),
                title: "Song One".into(),
            },
        ],
        discogs_credit: vec![
            DiscogsCreditRow {
                release_id: "61".into(),
                track_pos: "".into(),
                artist_id: "2".into(),
                artist_name: "Quayman (2)".into(),
                role: "Engineer, Producer".into(),
                credited_as: "".into(),
            },
            DiscogsCreditRow {
                release_id: "62".into(),
                track_pos: "".into(),
                artist_id: "2".into(),
                artist_name: "Quayman (2)".into(),
                role: "Recorded By".into(),
                credited_as: "Quayman".into(),
            },
            DiscogsCreditRow {
                release_id: "62".into(),
                track_pos: "".into(),
                artist_id: "2".into(),
                artist_name: "Quayman (2)".into(),
                role: "Mastered By".into(),
                credited_as: "K. Quayman".into(),
            },
            DiscogsCreditRow {
                release_id: "63".into(),
                track_pos: "".into(),
                artist_id: "9".into(),
                artist_name: "Only Thanked".into(),
                role: "Thanks".into(),
                credited_as: "".into(),
            },
        ],
        crosswalk_artist: vec![CrosswalkArtistRow {
            discogs_artist_id: "77".into(),
            mb_artist_gid: "00000008-0000-4000-8000-000000000008".into(),
        }],
        // Malformed Wikidata Discogs ID must be silently ignored (§13.1).
        wikidata: vec![WikidataPair(
            "00000009-0000-4000-8000-000000000009".into(),
            "not-a-decimal".into(),
        )],
        mb_group: vec![MbGroupRow {
            id: "500".into(),
            gid: "group-500".into(),
            artist_credit: "600".into(),
        }],
        mb_release: vec![MbReleaseRow {
            id: "701".into(),
            gid: "rel-701".into(),
            release_group: "500".into(),
            artist_credit: "600".into(),
        }],
        mb_credit_name: vec![MbCreditNameRow {
            artist_credit: "600".into(),
            gid: "00000008-0000-4000-8000-000000000008".into(),
        }],
        mb_track: vec![MbTrackRow {
            release: "701".into(),
            medium: "1".into(),
            position: "1".into(),
            name: "Song One".into(),
            recording: "r1".into(),
            track: "".into(),
        }],
        mb_recording_rel: vec![MbRecordingRelRow {
            recording: "r1".into(),
            rel_type: "instrument".into(),
            attributes: "guitar||additional|guitar".into(),
            artist: "p1".into(),
            name: "Person One".into(),
            credit: "".into(),
        }],
        mb_performance: vec![MbPerformanceRow {
            recording: "r1".into(),
            work: "901".into(),
        }],
        mb_work_rel: vec![MbWorkRelRow {
            work: "901".into(),
            rel_type: "composer".into(),
            attributes: "".into(),
            artist: "w1".into(),
            name: "Writer One".into(),
            credit: "".into(),
        }],
        mb_release_rel: vec![MbReleaseRelRow {
            release: "701".into(),
            rel_type: "producer".into(),
            attributes: "".into(),
            artist: "p1".into(),
            name: "Person One".into(),
            credit: "P. One".into(),
        }],
    }
}

#[test]
fn discogs_and_mb_detail_identity_and_people_dc() -> Result<(), Box<dyn Error>> {
    let tables = synthetic_tables();

    // Without the extensions
    let d_base = build_discogs_part(
        &tables,
        &DiscogsSelector::Master("904".into()),
        &BuildOptions::base(),
    )?;
    let d_base = d_base.ok_or("expected non-empty DiscogsPart")?;
    assert!(d_base.r_roles.is_none());
    assert!(d_base.sr.is_none());
    assert!(d_base.ei.is_none());
    assert!(d_base.en.is_none());
    assert_eq!(
        d_base.a,
        vec![
            "00000008-0000-4000-8000-000000000008".to_owned(),
            "6".to_owned()
        ]
    );
    assert_eq!(
        d_base.p,
        vec![(
            "2".to_owned(),
            "Quayman".to_owned(),
            vec!["K. Quayman".to_owned()]
        )]
    );

    // Default options: detail=true, identity=false
    let d_det = build_discogs_part(
        &tables,
        &DiscogsSelector::Master("904".into()),
        &BuildOptions::default(),
    )?
    .ok_or("expected non-empty DiscogsPart")?;
    assert!(d_det.r_roles.is_some());
    assert!(d_det.sr.is_some());
    assert!(d_det.ei.is_none());
    assert!(d_det.en.is_none());

    // Both detail and identity
    let d_both = build_discogs_part(
        &tables,
        &DiscogsSelector::Master("904".into()),
        &BuildOptions::detail_and_identity(),
    )?
    .ok_or("expected non-empty DiscogsPart")?;
    assert_eq!(d_both.ei, Some(vec![vec![61], vec![62]]));
    assert_eq!(d_both.en, Some(vec![63]));

    // people.dc: Quayman is in Recording on both editions, and in Producer and Mastering on
    // one each. The part has two editions, so one is not enough even where it may be.
    assert_eq!(
        derive_people_dc(&d_det, false, true),
        vec![("2".to_owned(), RoleClass::Recording)]
    );
    assert_eq!(
        derive_people_dc(&d_det, true, true),
        vec![("2".to_owned(), RoleClass::Recording)]
    );

    // Release 63 only thanks someone, so 61 is the single edition and its word is enough.
    let single = build_discogs_part(
        &tables,
        &DiscogsSelector::Releases(vec!["61".into(), "63".into()]),
        &BuildOptions::default(),
    )?
    .ok_or("expected non-empty DiscogsPart")?;
    assert!(derive_people_dc(&single, true, false).is_empty());
    assert_eq!(
        derive_people_dc(&single, true, true),
        vec![
            ("2".to_owned(), RoleClass::Producer),
            ("2".to_owned(), RoleClass::Recording),
        ]
    );

    // MusicBrainz part with detail
    let mb = build_mb_part(&tables, "group-500", &BuildOptions::default())?
        .ok_or("expected non-empty MbPart")?;
    assert_eq!(
        mb.r_roles,
        Some(vec![
            "composer".to_owned(),
            "instrument: additional, guitar, guitar".to_owned(),
            "producer".to_owned(),
        ])
    );

    // Empty part omission
    assert!(
        build_discogs_part(
            &tables,
            &DiscogsSelector::Releases(vec!["63".into()]),
            &BuildOptions::default()
        )?
        .is_none()
    );
    assert!(build_mb_part(&tables, "missing-group", &BuildOptions::default())?.is_none());

    Ok(())
}

#[test]
fn error_rejection_cases() {
    // 1. Duplicate Discogs release ID
    let mut t1 = synthetic_tables();
    t1.discogs_release.push(t1.discogs_release[0].clone());
    assert!(matches!(
        build_discogs_part(
            &t1,
            &DiscogsSelector::Master("904".into()),
            &BuildOptions::base()
        ),
        Err(BuildError::DuplicateIdentity {
            table: "discogs-release",
            key: "id",
            ..
        })
    ));

    // 2. Non-canonical decimal (leading zero)
    let mut t2 = synthetic_tables();
    t2.discogs_credit[0].artist_id = "02".into();
    assert!(matches!(
        build_discogs_part(
            &t2,
            &DiscogsSelector::Master("904".into()),
            &BuildOptions::base()
        ),
        Err(BuildError::InvalidDecimal { .. })
    ));

    // 3. Duplicate Discogs track seq
    let mut t3 = synthetic_tables();
    t3.discogs_track.push(t3.discogs_track[0].clone());
    assert!(matches!(
        build_discogs_part(
            &t3,
            &DiscogsSelector::Master("904".into()),
            &BuildOptions::base()
        ),
        Err(BuildError::DuplicateDiscogsSeq { .. })
    ));

    // 4. Duplicate MB group GID
    let mut t4 = synthetic_tables();
    t4.mb_group.push(MbGroupRow {
        id: "599".into(),
        gid: "group-500".into(),
        artist_credit: "600".into(),
    });
    assert!(matches!(
        build_mb_part(&t4, "group-500", &BuildOptions::base()),
        Err(BuildError::DuplicateIdentity {
            table: "mb-group",
            key: "gid",
            ..
        })
    ));

    // 5. §15.3 release ID outside 1..=2^63-1 fails when emit_identity=true
    let mut t5 = synthetic_tables();
    t5.discogs_release.push(DiscogsReleaseRow {
        id: "9223372036854775808".into(),
        master_id: "904".into(),
        artist_ids: "77".into(),
    });
    assert!(matches!(
        build_discogs_part(
            &t5,
            &DiscogsSelector::Master("904".into()),
            &BuildOptions::detail_and_identity()
        ),
        Err(BuildError::ReleaseIdOutOfRange(_))
    ));
    // Also release ID "0" rejected under emit_identity=true
    let mut t6 = synthetic_tables();
    t6.discogs_release.push(DiscogsReleaseRow {
        id: "0".into(),
        master_id: "904".into(),
        artist_ids: "77".into(),
    });
    assert!(matches!(
        build_discogs_part(
            &t6,
            &DiscogsSelector::Master("904".into()),
            &BuildOptions::detail_and_identity()
        ),
        Err(BuildError::ReleaseIdOutOfRange(_))
    ));

    // 6. Count overflow bounds (> 2^63-1 per row, > 2^64-1 total)
    assert!(matches!(
        validate_edition_counts([(i64::MAX as u64) + 1]),
        Err(BuildError::CountOverflow)
    ));
    assert!(matches!(
        validate_edition_counts([i64::MAX as u64, i64::MAX as u64, 2]),
        Err(BuildError::CountOverflow)
    ));
    assert!(validate_edition_counts([i64::MAX as u64, i64::MAX as u64, 1]).is_ok());
}

#[test]
fn crosswalk_ambiguity_empty_strip_and_unicode_counts() -> Result<(), Box<dyn Error>> {
    use atlas_credits::normalise::{is_decimal, is_py_isdigit, is_py_whitespace};

    // Exact Unicode 16.0.0 character-class counts verified against Python 3.14.
    let mut ws_count = 0usize;
    let mut non_nd_digit_count = 0usize;
    for cp in 0u32..=0x10_FFFF {
        if let Some(c) = char::from_u32(cp) {
            if is_py_whitespace(c) {
                ws_count += 1;
            }
            if is_py_isdigit(c) && !is_decimal(c) {
                non_nd_digit_count += 1;
            }
        }
    }
    assert_eq!(ws_count, 29);
    assert_eq!(non_nd_digit_count, 128);

    // Crosswalk ambiguity (`110` -> 2 MBIDs) must NOT fall through to Wikidata;
    // credited_as `" (2)"` strips to `""` and counts as `""` without falling back
    // to artist_name (§13.7).
    let tables = SourceTables {
        discogs_release: vec![DiscogsReleaseRow {
            id: "1".into(),
            master_id: "50".into(),
            artist_ids: "".into(),
        }],
        discogs_track: vec![DiscogsTrackRow {
            release_id: "1".into(),
            seq: "1".into(),
            position: "1".into(),
            title: "Track One".into(),
        }],
        discogs_credit: vec![
            DiscogsCreditRow {
                release_id: "1".into(),
                track_pos: "".into(),
                artist_id: "110".into(),
                artist_name: "Ambiguous Artist".into(),
                role: "Producer".into(),
                credited_as: " (2)".into(),
            },
            DiscogsCreditRow {
                release_id: "1".into(),
                track_pos: "".into(),
                artist_id: "110".into(),
                artist_name: "Ambiguous Artist".into(),
                role: "Mixed By".into(),
                credited_as: " (2)".into(),
            },
            DiscogsCreditRow {
                release_id: "1".into(),
                track_pos: "".into(),
                artist_id: "110".into(),
                artist_name: "Ambiguous Artist".into(),
                role: "Engineer".into(),
                credited_as: "".into(),
            },
        ],
        crosswalk_artist: vec![
            CrosswalkArtistRow {
                discogs_artist_id: "110".into(),
                mb_artist_gid: "mb-a".into(),
            },
            CrosswalkArtistRow {
                discogs_artist_id: "110".into(),
                mb_artist_gid: "mb-b".into(),
            },
        ],
        wikidata: vec![WikidataPair("mb-wd".into(), "110".into())],
        ..SourceTables::default()
    };

    let part = build_discogs_part(
        &tables,
        &DiscogsSelector::Master("50".into()),
        &BuildOptions::base(),
    )?
    .ok_or("expected non-empty DiscogsPart")?;

    // Key stayed "110" (not "mb-wd"); printed name is "" (count 2) > "Ambiguous Artist" (count 1).
    assert_eq!(
        part.p,
        vec![(
            "110".to_owned(),
            String::new(),
            vec!["Ambiguous Artist".to_owned()]
        )]
    );

    // Reverse row order must produce identical bytes.
    let mut rev = tables;
    rev.discogs_credit.reverse();
    rev.crosswalk_artist.reverse();
    let rev_part = build_discogs_part(
        &rev,
        &DiscogsSelector::Master("50".into()),
        &BuildOptions::base(),
    )?
    .ok_or("expected non-empty DiscogsPart")?;
    assert_eq!(part.to_compact_json()?, rev_part.to_compact_json()?);
    Ok(())
}

#[test]
fn display_dedup_strictly_mb_vs_dc_only() {
    use atlas_credits::display_dedup::{compute_display_dedup, is_mbid};
    use atlas_credits::{DiscogsPart, FORMAT_VERSION, MbPart, NORM_VERSION};
    use std::collections::BTreeMap;

    let mb_a = "11111111-2222-3333-4444-555555555555";
    let mb_b = "22222222-2222-3333-4444-555555555555";
    let mb_c = "33333333-2222-3333-4444-555555555555";
    let mb_d = "44444444-2222-3333-4444-555555555555";
    let mb_e = "55555555-2222-3333-4444-555555555555";
    let mb_f = "66666666-2222-3333-4444-555555555555";
    let mb_g = "77777777-2222-3333-4444-555555555555";
    let mb_h = "88888888-2222-3333-4444-555555555555";
    assert!(is_mbid(mb_a));
    assert!(!is_mbid("12345"));
    assert!(!is_mbid("plainname"));

    let mb_part = MbPart {
        r_roles: None,
        a: vec![],
        c: BTreeMap::new(),
        cr: None,
        format_version: FORMAT_VERSION,
        l: vec![],
        norm_version: NORM_VERSION,
        p: vec![
            // Unique 1:1 exact match candidate -> SHOULD merge dc "101" -> mb_a
            (mb_a.into(), "Alex Mercer".into(), vec![]),
            // Two distinct MBIDs sharing same name -> MUST NOT merge (no mb_vs_mb)
            (mb_b.into(), "Sam Taylor".into(), vec![]),
            (mb_c.into(), "Sam Taylor".into(), vec![]),
            // MBID already linked in dc_part -> MUST NOT merge another dc ID (no dc_vs_dc)
            (mb_d.into(), "Jordan Lee".into(), vec![]),
            // Two distinct unlinked dc IDs sharing same name -> MUST NOT merge (no dc_vs_dc)
            (mb_e.into(), "Chris Morgan".into(), vec![]),
            // Two distinct MBIDs in opposite parts -> MUST NOT collapse (no mb_vs_mb)
            (mb_f.into(), "Casey Quinn".into(), vec![]),
            // Unique 1:1 MBID vs unlinked plain-name key -> SHOULD merge "rileyvale" -> mb_h
            (mb_h.into(), "Riley Vale".into(), vec![]),
        ],
        r: vec![],
        rr: None,
    };

    let dc_part = DiscogsPart {
        r_roles: None,
        a: vec![],
        e: vec![],
        ei: None,
        en: None,
        format_version: FORMAT_VERSION,
        norm_version: NORM_VERSION,
        p: vec![
            ("101".into(), "Alex Mercer".into(), vec![]),
            ("202".into(), "Sam Taylor".into(), vec![]),
            (mb_d.into(), "Jordan Lee".into(), vec![]),
            ("303".into(), "Jordan Lee".into(), vec![]),
            ("404".into(), "Chris Morgan".into(), vec![]),
            ("405".into(), "Chris Morgan".into(), vec![]),
            // Distinct MB UUID in dc_part sharing same name as mb_f -> MUST NOT collapse!
            (mb_g.into(), "Casey Quinn".into(), vec![]),
            // Unlinked plain-name fallback key (artist_id=0) -> SHOULD merge into mb_h
            ("rileyvale".into(), "Riley Vale".into(), vec![]),
            // Two unlinked dc IDs with same name and no MB match -> MUST NOT merge
            ("501".into(), "Pat Rivera".into(), vec![]),
            ("502".into(), "Pat Rivera".into(), vec![]),
        ],
        s: vec![],
        sr: None,
        t: vec![],
    };

    let dedup = compute_display_dedup(Some(&mb_part), Some(&dc_part));
    assert_eq!(dedup.len(), 2);
    assert_eq!(dedup.resolve("101"), mb_a);
    assert_eq!(dedup.resolve("rileyvale"), mb_h);
    assert_eq!(dedup.resolve("202"), "202");
    assert_eq!(dedup.resolve("303"), "303");
    assert_eq!(dedup.resolve("404"), "404");
    assert_eq!(dedup.resolve("405"), "405");
    assert_eq!(dedup.resolve("501"), "501");
    assert_eq!(dedup.resolve("502"), "502");
    assert_eq!(dedup.resolve(mb_b), mb_b);
    assert_eq!(dedup.resolve(mb_c), mb_c);
    assert_eq!(dedup.resolve(mb_g), mb_g);

    // One-sided albums never dedup anything.
    assert!(compute_display_dedup(Some(&mb_part), None).is_empty());
    assert!(compute_display_dedup(None, Some(&dc_part)).is_empty());
}

#[test]
fn display_dedup_uppercase_uuids_and_no_double_suffix_strip() -> Result<(), Box<dyn Error>> {
    use atlas_credits::display_dedup::{compute_display_dedup, is_mbid};
    use atlas_credits::{DiscogsPart, FORMAT_VERSION, MbPart, NORM_VERSION};
    use std::collections::BTreeMap;

    let mb_lower = "11111111-2222-3333-4444-5555555555aa";
    let dc_upper_other = "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE";
    let mb_linked_lower = "22222222-2222-3333-4444-5555555555ff";
    let mb_linked_upper = "22222222-2222-3333-4444-5555555555FF";
    let mb_plain_a = "33333333-2222-3333-4444-555555555555";
    let mb_a_two = "44444444-2222-3333-4444-555555555555";

    assert!(is_mbid(mb_lower));
    assert!(is_mbid(dc_upper_other));
    assert!(is_mbid(mb_linked_upper));
    assert!(!is_mbid("GGGGGGGG-BBBB-CCCC-DDDD-EEEEEEEEEEEE"));

    // Build a real `DiscogsPart` for `"A (2) (3)"` so its canonical printed
    // name is `"A (2)"` (stripped once per §13.7).
    let tables = SourceTables {
        discogs_release: vec![DiscogsReleaseRow {
            id: "1".into(),
            master_id: "10".into(),
            artist_ids: "".into(),
        }],
        discogs_track: vec![DiscogsTrackRow {
            release_id: "1".into(),
            seq: "1".into(),
            position: "1".into(),
            title: "Track One".into(),
        }],
        discogs_credit: vec![DiscogsCreditRow {
            release_id: "1".into(),
            track_pos: "".into(),
            artist_id: "900".into(),
            artist_name: "A (2) (3)".into(),
            role: "Producer".into(),
            credited_as: "".into(),
        }],
        ..SourceTables::default()
    };
    let built_dc = build_discogs_part(
        &tables,
        &DiscogsSelector::Master("10".into()),
        &BuildOptions::base(),
    )?
    .ok_or("expected DiscogsPart")?;
    assert_eq!(built_dc.p, vec![("900".into(), "A (2)".into(), vec![])]);

    // Case 1: `"A (2)"` must NOT strip ` (2)` a second time to match MB artist `"A"`,
    // and uppercase UUIDs in `dc_part.p` must NEVER collapse into another MB UUID or
    // allow a second unlinked Discogs ID to collapse into the same MB UUID.
    let mb_part_no_match = MbPart {
        r_roles: None,
        a: vec![],
        c: BTreeMap::new(),
        cr: None,
        format_version: FORMAT_VERSION,
        l: vec![],
        norm_version: NORM_VERSION,
        p: vec![
            (mb_lower.into(), "Morgan Reid".into(), vec![]),
            (mb_linked_lower.into(), "Devon Blake".into(), vec![]),
            (mb_plain_a.into(), "A".into(), vec![]),
        ],
        r: vec![],
        rr: None,
    };
    let dc_part_mixed = DiscogsPart {
        r_roles: None,
        a: vec![],
        e: vec![],
        ei: None,
        en: None,
        format_version: FORMAT_VERSION,
        norm_version: NORM_VERSION,
        p: vec![
            (dc_upper_other.into(), "Morgan Reid".into(), vec![]),
            (mb_linked_upper.into(), "Devon Blake".into(), vec![]),
            ("777".into(), "Devon Blake".into(), vec![]),
            built_dc.p[0].clone(),
        ],
        s: vec![],
        sr: None,
        t: vec![],
    };
    let dedup1 = compute_display_dedup(Some(&mb_part_no_match), Some(&dc_part_mixed));
    assert!(dedup1.is_empty());
    assert_eq!(dedup1.resolve(dc_upper_other), dc_upper_other);
    assert_eq!(dedup1.resolve("777"), "777");
    assert_eq!(dedup1.resolve("900"), "900");

    // Case 2: `"A (2)"` DOES match an MB artist whose actual printed name is `"A (2)"`.
    let mb_part_exact_a2 = MbPart {
        r_roles: None,
        a: vec![],
        c: BTreeMap::new(),
        cr: None,
        format_version: FORMAT_VERSION,
        l: vec![],
        norm_version: NORM_VERSION,
        p: vec![(mb_a_two.into(), "A (2)".into(), vec![])],
        r: vec![],
        rr: None,
    };
    let dedup2 = compute_display_dedup(Some(&mb_part_exact_a2), Some(&built_dc));
    assert_eq!(dedup2.len(), 1);
    assert_eq!(dedup2.resolve("900"), mb_a_two);
    Ok(())
}

#[test]
fn hub_spec_validity_json_conformance_all_cases() -> Result<(), Box<dyn Error>> {
    use atlas_credits::{HubPartKind, validate_hub_part_bytes};
    use serde::Deserialize;
    use std::path::Path;

    #[derive(Deserialize)]
    struct ValidityCase {
        name: String,
        kind: String,
        base64: String,
        valid: bool,
    }

    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/validity.json");
    let cases: Vec<ValidityCase> = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
    assert_eq!(cases.len(), 30);

    for case in &cases {
        let kind = match case.kind.as_str() {
            "discogs" => HubPartKind::Discogs,
            "musicbrainz" => HubPartKind::MusicBrainz,
            other => return Err(format!("unknown kind {other:?}").into()),
        };
        let bytes = base64::engine::general_purpose::STANDARD.decode(&case.base64)?;
        let res = validate_hub_part_bytes(kind, &bytes);
        assert_eq!(
            res.is_ok(),
            case.valid,
            "validity case {:?} ({}) expected valid={}, got {:?}",
            case.name,
            case.kind,
            case.valid,
            res
        );
    }
    Ok(())
}

#[test]
fn hub_spec_section_15_4_optional_group_isolation() -> Result<(), Box<dyn Error>> {
    use atlas_credits::{HubPartKind, HubValidationError, validate_hub_part_bytes};

    // Valid Discogs part with both §15.1 role detail (including unused role in R)
    // and §15.3 edition identity.
    let valid_both = br#"{
        "R": ["Producer", "Unused Role"],
        "a": ["77"],
        "e": [[0, 0, 2]],
        "ei": [[10, 5]],
        "en": [20],
        "format_version": 1,
        "norm_version": 1,
        "p": [["10", "Ten", []]],
        "s": [{"p": [[0, null]]}],
        "sr": [{"p": [[0]]}],
        "t": [["trackone"]],
        "extra_unknown": "allowed"
    }"#;
    let res = validate_hub_part_bytes(HubPartKind::Discogs, valid_both)?;
    assert!(res.role_detail_valid);
    assert!(res.edition_identity_valid);
    assert!(res.dropped_extensions.is_empty());

    // Malformed `ei` (duplicate release ID across `ei` and `en`) drops ONLY edition
    // identity; role detail and base part remain valid (§15.4).
    let dup_ei_en = br#"{
        "R": ["Producer"],
        "a": [],
        "e": [[0, 0, 1]],
        "ei": [[1]],
        "en": [1],
        "format_version": 1,
        "norm_version": 1,
        "p": [["10", "Ten", []]],
        "s": [{"p": [[0, null]]}],
        "sr": [{"p": [[0]]}],
        "t": [["trackone"]]
    }"#;
    let res = validate_hub_part_bytes(HubPartKind::Discogs, dup_ei_en)?;
    assert!(res.role_detail_valid);
    assert!(!res.edition_identity_valid);
    assert_eq!(res.dropped_extensions.len(), 1);

    // Signed i64 overflow in `ei` drops ONLY edition identity while keeping role detail.
    let overflow_ei = br#"{
        "R": ["Producer"],
        "a": [],
        "e": [[0, 0, 2]],
        "ei": [[9223372036854775807, 1]],
        "en": [],
        "format_version": 1,
        "norm_version": 1,
        "p": [["10", "Ten", []]],
        "s": [{"p": [[0, null]]}],
        "sr": [{"p": [[0]]}],
        "t": [["trackone"]]
    }"#;
    let res = validate_hub_part_bytes(HubPartKind::Discogs, overflow_ei)?;
    assert!(res.role_detail_valid);
    assert!(!res.edition_identity_valid);
    assert_eq!(res.dropped_extensions.len(), 1);

    // Malformed `R`/`sr` (empty role index list) drops ONLY role detail while keeping
    // sound edition identity (`ei`/`en`).
    let bad_sr = br#"{
        "R": ["Producer"],
        "a": [],
        "e": [[0, 0, 1]],
        "ei": [[42]],
        "en": [],
        "format_version": 1,
        "norm_version": 1,
        "p": [["10", "Ten", []]],
        "s": [{"p": [[0, null]]}],
        "sr": [{"p": [[]]}],
        "t": [["trackone"]]
    }"#;
    let res = validate_hub_part_bytes(HubPartKind::Discogs, bad_sr)?;
    assert!(!res.role_detail_valid);
    assert!(res.edition_identity_valid);
    assert_eq!(res.dropped_extensions.len(), 1);

    // §12 comes first (§15.4): a fraction inside `ei` rejects the ENTIRE part.
    let frac_in_ei = br#"{
        "a": [],
        "e": [[0, 0, 1]],
        "ei": [[1.5]],
        "en": [],
        "format_version": 1,
        "norm_version": 1,
        "p": [["10", "Ten", []]],
        "s": [{"p": [[0, null]]}],
        "t": [["trackone"]]
    }"#;
    assert!(matches!(
        validate_hub_part_bytes(HubPartKind::Discogs, frac_in_ei),
        Err(HubValidationError::Json(_))
    ));

    // MusicBrainz partial role group (`R` present, `cr`/`rr` missing) drops role detail
    // without rejecting the base part.
    let mb_partial_roles = br#"{
        "R": ["producer"],
        "a": [],
        "c": {"p": [[0, [5]]]},
        "format_version": 1,
        "l": [[["trackone", 5], ["trackone", 6]]],
        "norm_version": 1,
        "p": [["11111111-0000-4000-8000-111111111111", "Name", []]],
        "r": [[0, {"p": [[0]]}]]
    }"#;
    let res = validate_hub_part_bytes(HubPartKind::MusicBrainz, mb_partial_roles)?;
    assert!(!res.role_detail_valid);
    assert!(!res.edition_identity_valid);
    assert_eq!(res.dropped_extensions.len(), 1);
    Ok(())
}

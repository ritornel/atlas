//! Runs the builder's side of the conformance fixtures in `conformance/`: normalisation,
//! byte encoding, the classes of roles, whole parts and parts with the optional extensions.
//! Every table is built in the order given and reversed, since row order must not matter
//! (`HUB-SPEC.md` §13.1).
//! `validity.json` is covered in `conformance_unit.rs`; the remaining files are for a hub.

use std::error::Error;
use std::path::Path;

use atlas_credits::normalise::normalise_title;
use atlas_credits::roles::{RoleClass, classify_discogs_role, split_discogs_role_text};
use atlas_credits::{
    BuildOptions, DiscogsSelector, SourceTables, WikidataPair, build_discogs_part, build_mb_part,
    encode_compact_json,
};
use base64::Engine;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

fn fixture<T: DeserializeOwned>(name: &str) -> Result<T, Box<dyn Error>> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance");
    Ok(serde_json::from_str(&std::fs::read_to_string(
        dir.join(name),
    )?)?)
}

#[test]
fn titles_normalise_as_the_spec_says() -> Result<(), Box<dyn Error>> {
    let cases: Vec<(Option<String>, String)> = fixture("normalise.json")?;
    assert!(!cases.is_empty());
    for (raw, expected) in &cases {
        assert_eq!(normalise_title(raw.as_deref()), *expected, "{raw:?}");
    }
    Ok(())
}

#[test]
fn values_encode_to_the_exact_bytes() -> Result<(), Box<dyn Error>> {
    let cases: Vec<BytesCase> = fixture("bytes.json")?;
    assert!(!cases.is_empty());
    for case in &cases {
        let expected = base64::engine::general_purpose::STANDARD.decode(&case.base64)?;
        assert_eq!(encode_compact_json(&case.value)?, expected, "{}", case.note);
    }
    Ok(())
}

#[test]
fn discogs_roles_have_the_classes_the_spec_gives() -> Result<(), Box<dyn Error>> {
    let cases: Vec<(String, Option<String>)> = fixture("roles.json")?;
    assert!(!cases.is_empty());
    for (text, expected) in &cases {
        let classes: Vec<_> = split_discogs_role_text(text)
            .into_iter()
            .map(|(role, detail)| classify_discogs_role(role, detail).map(RoleClass::code))
            .collect();
        assert_eq!(classes, [expected.as_deref()], "{text}");
    }
    Ok(())
}

#[test]
fn parts_build_to_the_exact_bytes() -> Result<(), Box<dyn Error>> {
    check_builder_cases(&fixture::<Vec<_>>("builder.json")?, &BuildOptions::base())
}

#[test]
fn parts_with_both_extensions_build_to_the_exact_bytes() -> Result<(), Box<dyn Error>> {
    let file: DetailFixtureFile = fixture("detail.json")?;
    check_builder_cases(&file.builder, &BuildOptions::detail_and_identity())
}

fn check_builder_cases(
    cases: &[BuilderCase],
    options: &BuildOptions,
) -> Result<(), Box<dyn Error>> {
    assert!(!cases.is_empty());
    for case in cases {
        let mut tables = case.tables.clone();
        tables.wikidata = case.wikidata.clone();
        for (order, tables) in [
            ("as given", &tables),
            ("reversed", &reverse_tables(&tables)),
        ] {
            let built = build_which_bytes(tables, &case.which, options);
            if case.error {
                assert!(built.is_err(), "{} ({order}): must be refused", case.name);
                continue;
            }
            let built = built?.map(String::from_utf8).transpose()?;
            assert_eq!(built, case.bytes, "{} ({order})", case.name);
        }
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
struct BytesCase {
    note: String,
    value: Value,
    base64: String,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum WhichSpec {
    Discogs { discogs: DiscogsWhich },
    MusicBrainz { musicbrainz: MbWhich },
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum DiscogsWhich {
    Master { master: String },
    Releases { releases: Vec<String> },
}

#[derive(Debug, Deserialize)]
struct MbWhich {
    group: String,
}

#[derive(Debug, Deserialize)]
struct BuilderCase {
    name: String,
    tables: SourceTables,
    #[serde(default)]
    wikidata: Vec<WikidataPair>,
    which: WhichSpec,
    #[serde(default)]
    bytes: Option<String>,
    #[serde(default)]
    error: bool,
}

#[derive(Debug, Deserialize)]
struct DetailFixtureFile {
    builder: Vec<BuilderCase>,
}

fn reverse_tables(tables: &SourceTables) -> SourceTables {
    let mut out = tables.clone();
    out.discogs_release.reverse();
    out.discogs_track.reverse();
    out.discogs_credit.reverse();
    out.crosswalk_artist.reverse();
    out.wikidata.reverse();
    out.mb_group.reverse();
    out.mb_release.reverse();
    out.mb_credit_name.reverse();
    out.mb_track.reverse();
    out.mb_release_rel.reverse();
    out.mb_recording_rel.reverse();
    out.mb_work_rel.reverse();
    out.mb_performance.reverse();
    out
}

fn build_which_bytes(
    tables: &SourceTables,
    which: &WhichSpec,
    options: &BuildOptions,
) -> Result<Option<Vec<u8>>, atlas_credits::BuildError> {
    match which {
        WhichSpec::Discogs { discogs } => {
            let selector = match discogs {
                DiscogsWhich::Master { master } => DiscogsSelector::Master(master.clone()),
                DiscogsWhich::Releases { releases } => DiscogsSelector::Releases(releases.clone()),
            };
            let part = build_discogs_part(tables, &selector, options)?;
            part.map(|p| p.to_compact_json()).transpose()
        }
        WhichSpec::MusicBrainz { musicbrainz } => {
            let part = build_mb_part(tables, &musicbrainz.group, options)?;
            part.map(|p| p.to_compact_json()).transpose()
        }
    }
}

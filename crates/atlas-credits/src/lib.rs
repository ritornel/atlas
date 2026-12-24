//! Builds the two credit parts of an album, from Discogs and from MusicBrainz, as
//! `docs/HUB-SPEC.md` specifies them. A `§` in this crate is a section of that document.

#![forbid(unsafe_code)]

pub mod discogs;
pub mod display_dedup;
pub mod musicbrainz;
pub mod normalise;
pub mod people_dc;
pub mod positions;
pub mod roles;
pub mod validate;

pub use validate::{
    HubPartKind, HubPartValidation, HubValidationError, validate_edition_identity_deltas,
    validate_hub_part_bytes,
};

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

use crate::normalise::normalise_title;
use crate::positions::normalise_position;

/// `format_version` defined by `HUB-SPEC.md` §1.
pub const FORMAT_VERSION: u32 = 1;
/// `norm_version` defined by `HUB-SPEC.md` §1 (Unicode 16.0.0).
pub const NORM_VERSION: u32 = 1;

/// Errors returned when source tables violate `HUB-SPEC.md` §13.1, §13.3, §13.8,
/// or §15.3 invariants.
#[derive(Debug, Error)]
pub enum BuildError {
    #[error("{field} is not a canonical ASCII decimal string: {value:?}")]
    InvalidDecimal { field: &'static str, value: String },

    #[error("duplicate {table} {key}: {value:?}")]
    DuplicateIdentity {
        table: &'static str,
        key: &'static str,
        value: String,
    },

    #[error("discogs release {release_id} has duplicate track seq {seq}")]
    DuplicateDiscogsSeq { release_id: String, seq: String },

    #[error("edition count exceeds format bounds (2^63 - 1 per row or 2^64 - 1 total)")]
    CountOverflow,

    #[error("release ID outside 1..=2^63-1 for §15.3 edition identity: {0:?}")]
    ReleaseIdOutOfRange(String),

    #[error("JSON serialization failed: {0}")]
    Json(#[from] serde_json::Error),
}

/// Switches controlling optional `HUB-SPEC.md` §15 extensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildOptions {
    /// Emit §15.1 / §15.2 role detail (`R`, `sr` / `cr`, `rr`, and split entries).
    /// Defaults to `true`.
    pub emit_detail: bool,
    /// Emit §15.3 Discogs edition identity (`ei`, `en`) and enforce release IDs
    /// in `1..=2^63-1`. Defaults to `false`.
    pub emit_identity: bool,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            emit_detail: true,
            emit_identity: false,
        }
    }
}

impl BuildOptions {
    /// Sections 1 to 13 alone, with both §15 extensions off.
    pub const fn base() -> Self {
        Self {
            emit_detail: false,
            emit_identity: false,
        }
    }

    /// With role detail (`R`, `sr` / `cr`, `rr`), without edition IDs.
    pub const fn detail_only() -> Self {
        Self {
            emit_detail: true,
            emit_identity: false,
        }
    }

    /// With role detail and edition identity (`ei`, `en`).
    pub const fn detail_and_identity() -> Self {
        Self {
            emit_detail: true,
            emit_identity: true,
        }
    }
}

/// Selector for building a Discogs part (§13.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscogsSelector {
    /// Every release whose `master_id` equals this canonical decimal string.
    Master(String),
    /// A set of lone release IDs (order, duplicates, and missing IDs immaterial).
    Releases(Vec<String>),
}

fn null_as_empty<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

/// Row of `discogs-release` (§13.1).
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
pub struct DiscogsReleaseRow {
    #[serde(default, deserialize_with = "null_as_empty")]
    pub id: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub master_id: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub artist_ids: String,
}

/// Row of `discogs-track` (§13.1).
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
pub struct DiscogsTrackRow {
    #[serde(default, deserialize_with = "null_as_empty")]
    pub release_id: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub seq: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub position: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub title: String,
}

/// Row of `discogs-credit` (§13.1).
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
pub struct DiscogsCreditRow {
    #[serde(default, deserialize_with = "null_as_empty")]
    pub release_id: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub track_pos: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub artist_id: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub artist_name: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub role: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub credited_as: String,
}

/// Row of `crosswalk-artist` (§13.1).
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
pub struct CrosswalkArtistRow {
    #[serde(default, deserialize_with = "null_as_empty")]
    pub discogs_artist_id: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub mb_artist_gid: String,
}

/// Pair of `(mb_artist_gid, discogs_artist_id)` from Wikidata (§13.1).
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
pub struct WikidataPair(pub String, pub String);

/// Row of `mb-group` (§13.1).
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
pub struct MbGroupRow {
    #[serde(default, deserialize_with = "null_as_empty")]
    pub id: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub gid: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub artist_credit: String,
}

/// Row of `mb-release` (§13.1).
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
pub struct MbReleaseRow {
    #[serde(default, deserialize_with = "null_as_empty")]
    pub id: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub gid: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub release_group: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub artist_credit: String,
}

/// Row of `mb-credit-name` (§13.1).
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
pub struct MbCreditNameRow {
    #[serde(default, deserialize_with = "null_as_empty")]
    pub artist_credit: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub gid: String,
}

/// Row of `mb-track` (§13.1).
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
pub struct MbTrackRow {
    #[serde(default, deserialize_with = "null_as_empty")]
    pub release: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub medium: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub position: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub name: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub recording: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub track: String,
}

/// Row of `mb-release-rel` (§13.1).
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
pub struct MbReleaseRelRow {
    #[serde(default, deserialize_with = "null_as_empty")]
    pub release: String,
    #[serde(rename = "type", default, deserialize_with = "null_as_empty")]
    pub rel_type: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub attributes: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub artist: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub name: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub credit: String,
}

/// Row of `mb-recording-rel` (§13.1).
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
pub struct MbRecordingRelRow {
    #[serde(default, deserialize_with = "null_as_empty")]
    pub recording: String,
    #[serde(rename = "type", default, deserialize_with = "null_as_empty")]
    pub rel_type: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub attributes: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub artist: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub name: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub credit: String,
}

/// Row of `mb-work-rel` (§13.1).
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
pub struct MbWorkRelRow {
    #[serde(default, deserialize_with = "null_as_empty")]
    pub work: String,
    #[serde(rename = "type", default, deserialize_with = "null_as_empty")]
    pub rel_type: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub attributes: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub artist: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub name: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub credit: String,
}

/// Row of `mb-performance` (§13.1).
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
pub struct MbPerformanceRow {
    #[serde(default, deserialize_with = "null_as_empty")]
    pub recording: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub work: String,
}

/// All source tables accepted by `HUB-SPEC.md` §13.1.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
pub struct SourceTables {
    #[serde(rename = "discogs-release", default)]
    pub discogs_release: Vec<DiscogsReleaseRow>,
    #[serde(rename = "discogs-track", default)]
    pub discogs_track: Vec<DiscogsTrackRow>,
    #[serde(rename = "discogs-credit", default)]
    pub discogs_credit: Vec<DiscogsCreditRow>,
    #[serde(rename = "crosswalk-artist", default)]
    pub crosswalk_artist: Vec<CrosswalkArtistRow>,
    #[serde(skip)]
    pub wikidata: Vec<WikidataPair>,
    #[serde(rename = "mb-group", default)]
    pub mb_group: Vec<MbGroupRow>,
    #[serde(rename = "mb-release", default)]
    pub mb_release: Vec<MbReleaseRow>,
    #[serde(rename = "mb-credit-name", default)]
    pub mb_credit_name: Vec<MbCreditNameRow>,
    #[serde(rename = "mb-track", default)]
    pub mb_track: Vec<MbTrackRow>,
    #[serde(rename = "mb-release-rel", default)]
    pub mb_release_rel: Vec<MbReleaseRelRow>,
    #[serde(rename = "mb-recording-rel", default)]
    pub mb_recording_rel: Vec<MbRecordingRelRow>,
    #[serde(rename = "mb-work-rel", default)]
    pub mb_work_rel: Vec<MbWorkRelRow>,
    #[serde(rename = "mb-performance", default)]
    pub mb_performance: Vec<MbPerformanceRow>,
}

/// People table entry: `[key, printed_name, [other_spellings]]`.
pub type PersonEntry = (String, String, Vec<String>);
/// Discogs credit entry: `[person_idx, null | [places]]`.
pub type DiscogsEntry = (usize, Option<Vec<i64>>);
/// Discogs credit sheet: `{class_code: [[person_idx, null | [places]], ...]}`.
pub type DiscogsSheet = BTreeMap<String, Vec<DiscogsEntry>>;
/// Discogs §15.1 role-index sheet parallel to `DiscogsSheet`.
pub type DiscogsSheetRoles = BTreeMap<String, Vec<Vec<usize>>>;
/// MusicBrainz recording-credit entry: `[person_idx, [units]]`.
pub type MbRecordingEntry = (usize, Vec<i64>);
/// MusicBrainz release-credit map for one track list: `{class_code: [[person_idx], ...]}`.
pub type MbReleaseCredits = BTreeMap<String, Vec<[usize; 1]>>;
/// MusicBrainz release-credit row: `[list_idx, {class_code: [[person_idx], ...]}]`.
pub type MbReleaseRowEntry = (usize, MbReleaseCredits);
/// MusicBrainz §15.2 role-index map parallel to `c` or a row of `r`.
pub type MbRoleMap = BTreeMap<String, Vec<Vec<usize>>>;

/// Compiled Discogs credit part (§2, §13.8, and optional §15.1 / §15.3).
///
/// Field declaration order matches §13.10 Unicode scalar order (`R`, `a`, `e`,
/// `ei`, `en`, `format_version`, `norm_version`, `p`, `s`, `sr`, `t`) so direct
/// `serde_json::to_vec` emits canonical §13.10 bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscogsPart {
    #[serde(rename = "R", default, skip_serializing_if = "Option::is_none")]
    pub r_roles: Option<Vec<String>>,
    pub a: Vec<String>,
    pub e: Vec<(usize, usize, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ei: Option<Vec<Vec<i64>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub en: Option<Vec<i64>>,
    pub format_version: u32,
    pub norm_version: u32,
    pub p: Vec<PersonEntry>,
    pub s: Vec<DiscogsSheet>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sr: Option<Vec<DiscogsSheetRoles>>,
    pub t: Vec<Vec<String>>,
}

/// Compiled MusicBrainz credit part (§3, §13.9, and optional §15.2).
///
/// Field declaration order matches §13.10 Unicode scalar order (`R`, `a`, `c`,
/// `cr`, `format_version`, `l`, `norm_version`, `p`, `r`, `rr`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MbPart {
    #[serde(rename = "R", default, skip_serializing_if = "Option::is_none")]
    pub r_roles: Option<Vec<String>>,
    pub a: Vec<String>,
    pub c: BTreeMap<String, Vec<MbRecordingEntry>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cr: Option<MbRoleMap>,
    pub format_version: u32,
    pub l: Vec<Vec<(String, i64)>>,
    pub norm_version: u32,
    pub p: Vec<PersonEntry>,
    pub r: Vec<MbReleaseRowEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rr: Option<Vec<MbRoleMap>>,
}

#[derive(Debug)]
pub(crate) struct IndexedDiscogsTrack {
    pub(crate) seq: String,
    pub(crate) position: String,
    pub(crate) norm_position: String,
    pub(crate) title: String,
}

#[derive(Debug)]
pub(crate) struct IndexedMbTrack {
    pub(crate) medium: String,
    pub(crate) position: String,
    pub(crate) track_gid: String,
    pub(crate) norm_name: String,
    pub(crate) recording: String,
}

#[derive(Debug)]
pub(crate) struct IndexedMbRel {
    pub(crate) rel_type: String,
    pub(crate) attributes: String,
    pub(crate) artist: String,
    pub(crate) name: String,
    pub(crate) credit: String,
}

/// Pre-indexed §13.6 artist ID links (crosswalk + Wikidata) that can be shared
/// across millions of single-album builds via [`Arc`].
#[derive(Debug, Default, Clone)]
pub struct ArtistIdLinks {
    crosswalk: HashMap<String, Option<String>>,
    wikidata: HashMap<String, Option<String>>,
}

impl ArtistIdLinks {
    /// Validate and index crosswalk + Wikidata artist ID link rows (§13.1, §13.6).
    pub fn from_rows(
        crosswalk_rows: &[CrosswalkArtistRow],
        wikidata_rows: &[WikidataPair],
    ) -> Result<Self, BuildError> {
        let mut raw_crosswalk: HashMap<String, HashSet<String>> = HashMap::new();
        for row in crosswalk_rows {
            validate_canonical_decimal(
                &row.discogs_artist_id,
                "crosswalk-artist discogs_artist_id",
                false,
            )?;
            raw_crosswalk
                .entry(row.discogs_artist_id.clone())
                .or_default()
                .insert(row.mb_artist_gid.clone());
        }
        let crosswalk = collapse_unique_links(raw_crosswalk);

        let mut raw_wikidata: HashMap<String, HashSet<String>> = HashMap::new();
        for WikidataPair(mbid, dc_id) in wikidata_rows {
            // §13.1: malformed Wikidata Discogs IDs are ignored, not build errors.
            if is_canonical_decimal(dc_id) {
                raw_wikidata
                    .entry(dc_id.clone())
                    .or_default()
                    .insert(mbid.clone());
            }
        }
        let wikidata = collapse_unique_links(raw_wikidata);

        Ok(Self {
            crosswalk,
            wikidata,
        })
    }

    /// §13.6 ID link lookup: crosswalk wins over Wikidata (even when ambiguous);
    /// Wikidata applies only when crosswalk has no entry for `key`.
    pub fn id_join<'a>(&'a self, key: &'a str) -> &'a str {
        if let Some(entry) = self.crosswalk.get(key) {
            return entry.as_deref().unwrap_or(key);
        }
        if let Some(entry) = self.wikidata.get(key) {
            return entry.as_deref().unwrap_or(key);
        }
        key
    }
}

/// Validated, pre-indexed view over [`SourceTables`] for fast multi-album builds.
#[derive(Debug)]
pub struct IndexedSource {
    pub(crate) discogs_releases: HashMap<String, DiscogsReleaseRow>,
    pub(crate) discogs_by_master: HashMap<String, Vec<String>>,
    pub(crate) discogs_tracks: HashMap<String, Vec<IndexedDiscogsTrack>>,
    pub(crate) discogs_credits: HashMap<String, Vec<DiscogsCreditRow>>,
    pub(crate) id_links: Arc<ArtistIdLinks>,
    pub(crate) mb_groups_by_gid: HashMap<String, MbGroupRow>,
    pub(crate) mb_releases_by_group: HashMap<String, Vec<MbReleaseRow>>,
    pub(crate) mb_credit_names: HashMap<String, BTreeSet<String>>,
    pub(crate) mb_tracks_by_release: HashMap<String, Vec<IndexedMbTrack>>,
    pub(crate) mb_release_rels: HashMap<String, Vec<IndexedMbRel>>,
    pub(crate) mb_recording_rels: HashMap<String, Vec<IndexedMbRel>>,
    pub(crate) mb_work_rels: HashMap<String, Vec<IndexedMbRel>>,
    pub(crate) mb_performances: HashMap<String, Vec<String>>,
}

impl IndexedSource {
    /// Validate all `HUB-SPEC.md` §13.1 / §13.3 invariants on `tables` and build
    /// lookup indices.
    pub fn from_tables(tables: &SourceTables) -> Result<Self, BuildError> {
        let id_links = Arc::new(ArtistIdLinks::from_rows(
            &tables.crosswalk_artist,
            &tables.wikidata,
        )?);
        Self::from_tables_with_links(tables, id_links)
    }

    /// Validate `tables` and build lookup indices reusing a shared pre-indexed
    /// [`ArtistIdLinks`] table (ignoring `tables.crosswalk_artist` and `tables.wikidata`).
    pub fn from_tables_with_links(
        tables: &SourceTables,
        id_links: Arc<ArtistIdLinks>,
    ) -> Result<Self, BuildError> {
        let mut discogs_releases: HashMap<String, DiscogsReleaseRow> =
            HashMap::with_capacity(tables.discogs_release.len());
        let mut discogs_by_master: HashMap<String, Vec<String>> = HashMap::new();
        for row in &tables.discogs_release {
            validate_canonical_decimal(&row.id, "discogs-release id", false)?;
            validate_canonical_decimal(&row.master_id, "discogs-release master_id", true)?;
            for aid in row.artist_ids.split('|') {
                validate_canonical_decimal(aid, "discogs-release artist_ids", true)?;
            }
            if discogs_releases.contains_key(&row.id) {
                return Err(BuildError::DuplicateIdentity {
                    table: "discogs-release",
                    key: "id",
                    value: row.id.clone(),
                });
            }
            if !row.master_id.is_empty() {
                discogs_by_master
                    .entry(row.master_id.clone())
                    .or_default()
                    .push(row.id.clone());
            }
            discogs_releases.insert(row.id.clone(), row.clone());
        }
        for ids in discogs_by_master.values_mut() {
            ids.sort_unstable_by(|a, b| cmp_canonical_decimal(a, b));
        }

        let mut discogs_tracks: HashMap<String, Vec<IndexedDiscogsTrack>> = HashMap::new();
        for row in &tables.discogs_track {
            validate_canonical_decimal(&row.release_id, "discogs-track release_id", false)?;
            validate_canonical_decimal(&row.seq, "discogs-track seq", false)?;
            discogs_tracks
                .entry(row.release_id.clone())
                .or_default()
                .push(IndexedDiscogsTrack {
                    seq: row.seq.clone(),
                    position: row.position.clone(),
                    norm_position: normalise_position(&row.position),
                    title: row.title.clone(),
                });
        }
        for (release_id, lines) in &mut discogs_tracks {
            lines.sort_unstable_by(|a, b| cmp_canonical_decimal(&a.seq, &b.seq));
            for pair in lines.windows(2) {
                if pair[0].seq == pair[1].seq {
                    return Err(BuildError::DuplicateDiscogsSeq {
                        release_id: release_id.clone(),
                        seq: pair[0].seq.clone(),
                    });
                }
            }
        }

        let mut discogs_credits: HashMap<String, Vec<DiscogsCreditRow>> = HashMap::new();
        for row in &tables.discogs_credit {
            validate_canonical_decimal(&row.release_id, "discogs-credit release_id", false)?;
            validate_canonical_decimal(&row.artist_id, "discogs-credit artist_id", true)?;
            discogs_credits
                .entry(row.release_id.clone())
                .or_default()
                .push(row.clone());
        }

        let mut mb_group_ids: HashSet<String> = HashSet::with_capacity(tables.mb_group.len());
        let mut mb_groups_by_gid: HashMap<String, MbGroupRow> =
            HashMap::with_capacity(tables.mb_group.len());
        for row in &tables.mb_group {
            validate_canonical_decimal(&row.id, "mb-group id", false)?;
            validate_canonical_decimal(&row.artist_credit, "mb-group artist_credit", false)?;
            if !mb_group_ids.insert(row.id.clone()) {
                return Err(BuildError::DuplicateIdentity {
                    table: "mb-group",
                    key: "id",
                    value: row.id.clone(),
                });
            }
            if mb_groups_by_gid.contains_key(&row.gid) {
                return Err(BuildError::DuplicateIdentity {
                    table: "mb-group",
                    key: "gid",
                    value: row.gid.clone(),
                });
            }
            mb_groups_by_gid.insert(row.gid.clone(), row.clone());
        }

        let mut mb_release_ids: HashSet<String> = HashSet::with_capacity(tables.mb_release.len());
        let mut mb_release_gids: HashSet<String> = HashSet::with_capacity(tables.mb_release.len());
        let mut mb_releases_by_group: HashMap<String, Vec<MbReleaseRow>> = HashMap::new();
        for row in &tables.mb_release {
            validate_canonical_decimal(&row.id, "mb-release id", false)?;
            validate_canonical_decimal(&row.release_group, "mb-release release_group", false)?;
            validate_canonical_decimal(&row.artist_credit, "mb-release artist_credit", true)?;
            if !mb_release_ids.insert(row.id.clone()) {
                return Err(BuildError::DuplicateIdentity {
                    table: "mb-release",
                    key: "id",
                    value: row.id.clone(),
                });
            }
            if !mb_release_gids.insert(row.gid.clone()) {
                return Err(BuildError::DuplicateIdentity {
                    table: "mb-release",
                    key: "gid",
                    value: row.gid.clone(),
                });
            }
            mb_releases_by_group
                .entry(row.release_group.clone())
                .or_default()
                .push(row.clone());
        }
        for rels in mb_releases_by_group.values_mut() {
            rels.sort_unstable_by(|a, b| cmp_canonical_decimal(&a.id, &b.id));
        }

        let mut mb_credit_names: HashMap<String, BTreeSet<String>> = HashMap::new();
        for row in &tables.mb_credit_name {
            validate_canonical_decimal(&row.artist_credit, "mb-credit-name artist_credit", false)?;
            mb_credit_names
                .entry(row.artist_credit.clone())
                .or_default()
                .insert(row.gid.clone());
        }

        let mut mb_tracks_by_release: HashMap<String, Vec<IndexedMbTrack>> = HashMap::new();
        for row in &tables.mb_track {
            validate_canonical_decimal(&row.release, "mb-track release", false)?;
            validate_canonical_decimal(&row.medium, "mb-track medium", false)?;
            validate_canonical_decimal(&row.position, "mb-track position", false)?;
            mb_tracks_by_release
                .entry(row.release.clone())
                .or_default()
                .push(IndexedMbTrack {
                    medium: row.medium.clone(),
                    position: row.position.clone(),
                    track_gid: row.track.clone(),
                    norm_name: normalise_title(Some(&row.name)),
                    recording: row.recording.clone(),
                });
        }
        for tracks in mb_tracks_by_release.values_mut() {
            tracks.sort_by(|a, b| {
                cmp_canonical_decimal(&a.medium, &b.medium)
                    .then_with(|| cmp_canonical_decimal(&a.position, &b.position))
                    .then_with(|| a.track_gid.cmp(&b.track_gid))
                    .then_with(|| a.norm_name.cmp(&b.norm_name))
                    .then_with(|| a.recording.cmp(&b.recording))
            });
        }

        let mut mb_release_rels: HashMap<String, Vec<IndexedMbRel>> = HashMap::new();
        for row in &tables.mb_release_rel {
            validate_canonical_decimal(&row.release, "mb-release-rel release", false)?;
            mb_release_rels
                .entry(row.release.clone())
                .or_default()
                .push(IndexedMbRel {
                    rel_type: row.rel_type.clone(),
                    attributes: row.attributes.clone(),
                    artist: row.artist.clone(),
                    name: row.name.clone(),
                    credit: row.credit.clone(),
                });
        }

        let mut mb_recording_rels: HashMap<String, Vec<IndexedMbRel>> = HashMap::new();
        for row in &tables.mb_recording_rel {
            mb_recording_rels
                .entry(row.recording.clone())
                .or_default()
                .push(IndexedMbRel {
                    rel_type: row.rel_type.clone(),
                    attributes: row.attributes.clone(),
                    artist: row.artist.clone(),
                    name: row.name.clone(),
                    credit: row.credit.clone(),
                });
        }

        let mut mb_work_rels: HashMap<String, Vec<IndexedMbRel>> = HashMap::new();
        for row in &tables.mb_work_rel {
            validate_canonical_decimal(&row.work, "mb-work-rel work", false)?;
            mb_work_rels
                .entry(row.work.clone())
                .or_default()
                .push(IndexedMbRel {
                    rel_type: row.rel_type.clone(),
                    attributes: row.attributes.clone(),
                    artist: row.artist.clone(),
                    name: row.name.clone(),
                    credit: row.credit.clone(),
                });
        }

        let mut mb_performances: HashMap<String, Vec<String>> = HashMap::new();
        for row in &tables.mb_performance {
            validate_canonical_decimal(&row.work, "mb-performance work", false)?;
            mb_performances
                .entry(row.recording.clone())
                .or_default()
                .push(row.work.clone());
        }

        Ok(Self {
            discogs_releases,
            discogs_by_master,
            discogs_tracks,
            discogs_credits,
            id_links,
            mb_groups_by_gid,
            mb_releases_by_group,
            mb_credit_names,
            mb_tracks_by_release,
            mb_release_rels,
            mb_recording_rels,
            mb_work_rels,
            mb_performances,
        })
    }

    /// §13.6 ID link lookup: crosswalk wins over Wikidata (even when ambiguous);
    /// Wikidata applies only when crosswalk has no entry for `key`.
    pub(crate) fn id_join<'a>(&'a self, key: &'a str) -> &'a str {
        self.id_links.id_join(key)
    }

    /// Build a Discogs part for `selector` from this pre-indexed source.
    pub fn build_discogs_part(
        &self,
        selector: &DiscogsSelector,
        options: &BuildOptions,
    ) -> Result<Option<DiscogsPart>, BuildError> {
        discogs::build_discogs_part_indexed(self, selector, options)
    }

    /// Build a MusicBrainz part for `group_gid` from this pre-indexed source.
    pub fn build_mb_part(
        &self,
        group_gid: &str,
        options: &BuildOptions,
    ) -> Result<Option<MbPart>, BuildError> {
        musicbrainz::build_mb_part_indexed(self, group_gid, options)
    }
}

/// Build a Discogs part from raw [`SourceTables`] (§13.1–§13.8, §15.1, §15.3).
pub fn build_discogs_part(
    tables: &SourceTables,
    selector: &DiscogsSelector,
    options: &BuildOptions,
) -> Result<Option<DiscogsPart>, BuildError> {
    let indexed = IndexedSource::from_tables(tables)?;
    indexed.build_discogs_part(selector, options)
}

/// Build a Discogs part reusing a shared [`ArtistIdLinks`] table.
pub fn build_discogs_part_with_links(
    tables: &SourceTables,
    id_links: Arc<ArtistIdLinks>,
    selector: &DiscogsSelector,
    options: &BuildOptions,
) -> Result<Option<DiscogsPart>, BuildError> {
    let indexed = IndexedSource::from_tables_with_links(tables, id_links)?;
    indexed.build_discogs_part(selector, options)
}

/// Build a MusicBrainz part from raw [`SourceTables`] (§13.1–§13.9, §15.2).
pub fn build_mb_part(
    tables: &SourceTables,
    group_gid: &str,
    options: &BuildOptions,
) -> Result<Option<MbPart>, BuildError> {
    let indexed = IndexedSource::from_tables(tables)?;
    indexed.build_mb_part(group_gid, options)
}

/// Encode any serializable value into `HUB-SPEC.md` §13.10 canonical compact
/// UTF-8 JSON bytes (no whitespace, member names sorted by Unicode scalar
/// value, short escapes + lowercase `\u00xx` for other controls, nothing else
/// escaped, no BOM or trailing newline).
pub fn encode_compact_json<T: Serialize>(value: &T) -> Result<Vec<u8>, BuildError> {
    // Converting via `serde_json::Value` (whose Map is backed by `BTreeMap` in
    // this workspace) guarantees scalar key order for any `T: Serialize`.
    let json_val = serde_json::to_value(value)?;
    Ok(serde_json::to_vec(&json_val)?)
}

impl DiscogsPart {
    /// Encode directly to §13.10 canonical compact UTF-8 JSON bytes.
    pub fn to_compact_json(&self) -> Result<Vec<u8>, BuildError> {
        Ok(serde_json::to_vec(self)?)
    }
}

impl MbPart {
    /// Encode directly to §13.10 canonical compact UTF-8 JSON bytes.
    pub fn to_compact_json(&self) -> Result<Vec<u8>, BuildError> {
        Ok(serde_json::to_vec(self)?)
    }
}

/// Check whether `s` is a canonical ASCII decimal string (`0` or `[1-9][0-9]*`).
#[inline]
pub fn is_canonical_decimal(s: &str) -> bool {
    let bytes = s.as_bytes();
    match bytes {
        [] => false,
        [b'0'] => true,
        [b'1'..=b'9', rest @ ..] => rest.iter().all(u8::is_ascii_digit),
        _ => false,
    }
}

fn validate_canonical_decimal(
    value: &str,
    field: &'static str,
    allow_empty: bool,
) -> Result<(), BuildError> {
    if (allow_empty && value.is_empty()) || is_canonical_decimal(value) {
        Ok(())
    } else {
        Err(BuildError::InvalidDecimal {
            field,
            value: value.to_owned(),
        })
    }
}

/// Numeric ordering for two validated canonical ASCII decimal strings.
#[inline]
pub(crate) fn cmp_canonical_decimal(a: &str, b: &str) -> Ordering {
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

/// Validate §13.8.5 edition count bounds (`<= 2^63 - 1` per row, `<= 2^64 - 1` total).
pub fn validate_edition_counts<I: IntoIterator<Item = u64>>(counts: I) -> Result<(), BuildError> {
    let max_row = i64::MAX as u64;
    let mut total: u64 = 0;
    for count in counts {
        if count > max_row {
            return Err(BuildError::CountOverflow);
        }
        total = total.checked_add(count).ok_or(BuildError::CountOverflow)?;
    }
    Ok(())
}

fn collapse_unique_links(raw: HashMap<String, HashSet<String>>) -> HashMap<String, Option<String>> {
    raw.into_iter()
        .map(|(k, vals)| {
            let unique = if vals.len() == 1 {
                vals.into_iter().next()
            } else {
                None
            };
            (k, unique)
        })
        .collect()
}

pub(crate) fn finalize_people_table(
    used_keys: &BTreeSet<String>,
    spellings: &HashMap<String, HashMap<String, u64>>,
) -> (Vec<PersonEntry>, HashMap<String, usize>) {
    let mut table = Vec::with_capacity(used_keys.len());
    let mut place = HashMap::with_capacity(used_keys.len());

    for (idx, key) in used_keys.iter().enumerate() {
        let (printed_name, others) = match spellings.get(key) {
            Some(counts) if !counts.is_empty() => {
                let mut best: Option<(&str, u64)> = None;
                for (spelling, &cnt) in counts {
                    let take = match best {
                        None => true,
                        Some((best_sp, best_cnt)) => {
                            cnt > best_cnt || (cnt == best_cnt && spelling.as_str() < best_sp)
                        }
                    };
                    if take {
                        best = Some((spelling.as_str(), cnt));
                    }
                }
                let printed = best.map(|(sp, _)| sp.to_owned()).unwrap_or_default();
                let mut other_list: Vec<String> = counts
                    .keys()
                    .filter(|s| s.as_str() != printed.as_str())
                    .cloned()
                    .collect();
                other_list.sort_unstable();
                (printed, other_list)
            }
            _ => (key.clone(), Vec::new()),
        };
        table.push((key.clone(), printed_name, others));
        place.insert(key.clone(), idx);
    }

    (table, place)
}

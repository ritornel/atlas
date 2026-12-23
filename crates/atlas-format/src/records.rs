//! Serde record types for Atlas v1 JSON namespaces (`albums`, `people`, `id/*`,
//! `redirects`, `gid_redirects`, Layer 2, and Layer 3; namespace 2
//! `album_extra` is reserved/deprecated).

use std::collections::{BTreeMap, HashSet};

use atlas_credits::roles::RoleClass;
use atlas_credits::{
    DiscogsPart, FORMAT_VERSION, MbPart, MbRoleMap, NORM_VERSION, PersonEntry,
    is_canonical_decimal, validate_edition_counts, validate_edition_identity_deltas,
};
use serde::{Deserialize, Serialize};

use crate::AtlasFormatError;
use crate::caps::{
    MAX_CREDITS_PARSE, MAX_JSON_DEPTH, MAX_STRING_BYTES_PARSE, MAX_TITLE_CANDIDATES_PARSE,
    MAX_TRACKS_PARSE, MAX_URL_BYTES_PARSE, MAX_URLS_PARSE,
};
use crate::manifest::parse_strict_json;
use crate::normalize::is_allowlisted_outbound_url;
use crate::registry::NamespaceId;

fn is_false(b: &bool) -> bool {
    !*b
}

// --- Stage 1: id/discid and id/cdstubs ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscIdCandidate {
    pub rg: String,
    pub r: String,
    pub mp: u32,
    pub tc: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscIdRecord {
    pub c: Vec<DiscIdCandidate>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CdStubRecord {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub a: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub t: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tc: Option<u32>,
}

// --- Stage 2: id/barcode ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BarcodeCandidate {
    pub id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tc: Vec<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub th: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BarcodeRecord {
    pub c: Vec<BarcodeCandidate>,
}

// --- Stage 4: id/title ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TitleCandidate {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<i32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tc: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TitleRecord {
    pub c: Vec<TitleCandidate>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
}

// --- Redirects ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RedirectRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rg: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dc_m: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dc_r: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GidRedirectRecord {
    pub to: String,
}

// --- Albums ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtistCreditEntry {
    pub id: String,
    pub n: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrackEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub d: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p: Option<u32>,
    pub t: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ds: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rec: Option<String>,
}

/// Provenance marker for a compiler-derived MB ↔ Discogs album link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DerivedLink {
    pub tier: String,
    pub dc_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StudioCompanyEntry {
    pub k: String,
    pub n: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dc_id: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UrlEntry {
    pub k: String,
    pub u: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MbPlaceEntry {
    pub k: String,
    pub n: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub area: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MbSeriesEntry {
    pub id: String,
    pub n: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MbLineageEntry {
    pub k: String,
    pub rec: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MbExtraData {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub places: Vec<MbPlaceEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub series: Vec<MbSeriesEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub iswc: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lineage: Vec<MbLineageEntry>,
}

impl MbExtraData {
    pub fn is_empty(&self) -> bool {
        self.places.is_empty()
            && self.series.is_empty()
            && self.iswc.is_empty()
            && self.lineage.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlbumRecord {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub k: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub t: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pt: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub st: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ac: Vec<ArtistCreditEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dc_m: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mb_r: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qid: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tr: Vec<TrackEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mb_p: Option<MbPart>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dc_p: Option<DiscogsPart>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dl: Option<DerivedLink>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub g: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub s: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub st_co: Vec<StudioCompanyEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub urls: Vec<UrlEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mb_x: Option<MbExtraData>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
}

// --- People ---

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LifeSpan {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub b: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub e: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub ended: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscogsArtistGraph {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub m: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub g: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub a: Vec<u32>,
}

impl DiscogsArtistGraph {
    pub fn is_empty(&self) -> bool {
        self.m.is_empty() && self.g.is_empty() && self.a.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonRecord {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub n: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sn: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ty: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ls: Option<LifeSpan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ar: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dc_ids: Vec<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qid: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub isni: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ipi: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enwiki: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p18: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub urls: Vec<UrlEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rel_mb: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dc_g: Option<DiscogsArtistGraph>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nv: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dg: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mc: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dc: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub special_purpose: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
}

// --- Layer 2: Muziekweb & AcousticBrainz ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MuziekwebPerformer {
    pub mw_id: String,
    pub n: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MuziekwebRecord {
    pub mw_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mw_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub genres: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub performers: Vec<MuziekwebPerformer>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcousticBrainzRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bpm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loudness: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dyn_cplx: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub danceability: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onset_rate: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n_sub: Option<u32>,
}

// --- Layer 3: Wikimedia Enterprise Structured Contents ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WikiTasl {
    pub title: String,
    pub url: String,
    pub rev_id: u64,
    pub date_modified: String,
    pub license_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WikiRecord {
    pub tasl: WikiTasl,
    #[serde(default, rename = "abstract", skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub infobox: BTreeMap<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inf_in: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inf_out: Vec<u32>,
}

fn check_json_string_lengths(val: &serde_json::Value) -> Result<(), AtlasFormatError> {
    match val {
        serde_json::Value::String(s) => {
            if s.len() > MAX_STRING_BYTES_PARSE {
                return Err(AtlasFormatError::InvalidJson(format!(
                    "JSON string length {} exceeds {MAX_STRING_BYTES_PARSE}",
                    s.len()
                )));
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                check_json_string_lengths(item)?;
            }
        }
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                if k.len() > MAX_STRING_BYTES_PARSE {
                    return Err(AtlasFormatError::InvalidJson(format!(
                        "JSON key length {} exceeds {MAX_STRING_BYTES_PARSE}",
                        k.len()
                    )));
                }
                check_json_string_lengths(v)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_url_entries(urls: &[UrlEntry]) -> Result<(), AtlasFormatError> {
    if urls.len() > MAX_URLS_PARSE {
        return Err(AtlasFormatError::InvalidJson(format!(
            "urls length {} exceeds {MAX_URLS_PARSE}",
            urls.len()
        )));
    }
    for entry in urls {
        if entry.u.len() > MAX_URL_BYTES_PARSE {
            return Err(AtlasFormatError::InvalidJson(format!(
                "URL byte length {} exceeds {MAX_URL_BYTES_PARSE}",
                entry.u.len()
            )));
        }
        if !is_allowlisted_outbound_url(&entry.k, &entry.u) {
            return Err(AtlasFormatError::InvalidJson(format!(
                "disallowed outbound URL kind='{}' url='{}'",
                entry.k, entry.u
            )));
        }
    }
    Ok(())
}

/// Strictly validate an untrusted JSON record payload against the **canonical
/// archive profile** for `ns` and hard parser safety ceilings.
///
/// Enforces:
/// - strict UTF-8, recursive duplicate-key rejection, and nesting depth `<= 32`
/// - top-level JSON object without overflow-stub keys (`"b"` or `"p"`)
/// - recursive `MAX_STRING_BYTES_PARSE` (`65_536`) cap on every string and key
/// - `deny_unknown_fields` typed deserialization for `ns` (compiled archive
///   shards reject unknown fields and malformed §15 credit detail/identity
///   groups outright as corrupt archive data; for `HUB-SPEC.md` §12/§15
///   hub-acceptance semantics—which allow unknown top-level fields and drop
///   malformed optional groups independently—use
///   [`atlas_credits::validate_hub_part_bytes`])
/// - all hard parser list-length ceilings and outbound URL allowlist checks
pub fn validate_namespace_record(
    ns: NamespaceId,
    json_bytes: &[u8],
) -> Result<(), AtlasFormatError> {
    if ns == NamespaceId::IdDurDs {
        return Err(AtlasFormatError::InvalidJson(
            "id/dur_ds is a binary namespace, not JSON".into(),
        ));
    }
    if ns == NamespaceId::AlbumExtra {
        return Err(AtlasFormatError::InvalidJson(
            "namespace 2 (album_extra) is reserved/deprecated".into(),
        ));
    }

    let val: serde_json::Value = parse_strict_json(json_bytes, MAX_JSON_DEPTH)?;
    let obj = val.as_object().ok_or_else(|| {
        AtlasFormatError::InvalidJson("record payload must be a JSON object".into())
    })?;
    if obj.contains_key("b") || obj.contains_key("p") {
        return Err(AtlasFormatError::InvalidOverflowStub(
            "recursive overflow stub keys ('b'/'p') forbidden in record payload".into(),
        ));
    }
    check_json_string_lengths(&val)?;

    let bad = |e: serde_json::Error| AtlasFormatError::InvalidJson(e.to_string());
    match ns {
        NamespaceId::Albums => {
            let rec: AlbumRecord = serde_json::from_value(val).map_err(bad)?;
            if rec.tr.len() > MAX_TRACKS_PARSE {
                return Err(AtlasFormatError::InvalidJson(format!(
                    "album tracks length {} exceeds {MAX_TRACKS_PARSE}",
                    rec.tr.len()
                )));
            }
            if let Some(ref mb_p) = rec.mb_p {
                validate_mb_part(mb_p)?;
            }
            if let Some(ref dc_p) = rec.dc_p {
                validate_discogs_part(dc_p)?;
            }
            if let Some(ref dl) = rec.dl {
                validate_derived_link(dl)?;
            }
            validate_url_entries(&rec.urls)?;
        }
        NamespaceId::People => {
            let rec: PersonRecord = serde_json::from_value(val).map_err(bad)?;
            if rec.nv.len() > MAX_CREDITS_PARSE {
                return Err(AtlasFormatError::InvalidJson(format!(
                    "person nv length {} exceeds {MAX_CREDITS_PARSE}",
                    rec.nv.len()
                )));
            }
            if rec.dg.len() > MAX_CREDITS_PARSE {
                return Err(AtlasFormatError::InvalidJson(format!(
                    "person dg length {} exceeds {MAX_CREDITS_PARSE}",
                    rec.dg.len()
                )));
            }
            if rec.mc.len() > MAX_CREDITS_PARSE {
                return Err(AtlasFormatError::InvalidJson(format!(
                    "person mc length {} exceeds {MAX_CREDITS_PARSE}",
                    rec.mc.len()
                )));
            }
            if rec.dc.len() > MAX_CREDITS_PARSE {
                return Err(AtlasFormatError::InvalidJson(format!(
                    "person dc length {} exceeds {MAX_CREDITS_PARSE}",
                    rec.dc.len()
                )));
            }
            validate_url_entries(&rec.urls)?;
        }
        NamespaceId::IdDiscId => {
            let _: DiscIdRecord = serde_json::from_value(val).map_err(bad)?;
        }
        NamespaceId::IdCdStubs => {
            let _: CdStubRecord = serde_json::from_value(val).map_err(bad)?;
        }
        NamespaceId::IdBarcode => {
            let _: BarcodeRecord = serde_json::from_value(val).map_err(bad)?;
        }
        NamespaceId::IdTitle => {
            let rec: TitleRecord = serde_json::from_value(val).map_err(bad)?;
            if rec.c.len() > MAX_TITLE_CANDIDATES_PARSE {
                return Err(AtlasFormatError::InvalidJson(format!(
                    "id/title candidates length {} exceeds {MAX_TITLE_CANDIDATES_PARSE}",
                    rec.c.len()
                )));
            }
        }
        NamespaceId::Redirects => {
            let _: RedirectRecord = serde_json::from_value(val).map_err(bad)?;
        }
        NamespaceId::GidRedirects => {
            let _: GidRedirectRecord = serde_json::from_value(val).map_err(bad)?;
        }
        NamespaceId::Layer2Muziekweb => {
            let rec: MuziekwebRecord = serde_json::from_value(val).map_err(bad)?;
            if let Some(ref url) = rec.mw_url {
                validate_overlay_url("muziekweb", url)?;
            }
        }
        NamespaceId::Layer2AcousticBrainz => {
            let _: AcousticBrainzRecord = serde_json::from_value(val).map_err(bad)?;
        }
        NamespaceId::Layer3Wiki => {
            let rec: WikiRecord = serde_json::from_value(val).map_err(bad)?;
            validate_overlay_url("wikipedia", &rec.tasl.url)?;
        }
        NamespaceId::AlbumExtra | NamespaceId::IdDurDs => unreachable!(),
    }
    Ok(())
}

fn validate_overlay_url(kind: &str, url: &str) -> Result<(), AtlasFormatError> {
    if url.len() > MAX_URL_BYTES_PARSE {
        return Err(AtlasFormatError::InvalidJson(format!(
            "{kind} url byte length {} exceeds {MAX_URL_BYTES_PARSE}",
            url.len()
        )));
    }
    let allowed = if kind == "muziekweb" {
        is_allowlisted_muziekweb_url(url)
    } else {
        is_allowlisted_outbound_url(kind, url)
    };
    if !allowed {
        return Err(AtlasFormatError::InvalidJson(format!(
            "disallowed {kind} overlay url"
        )));
    }
    Ok(())
}

fn is_allowlisted_muziekweb_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    if rest.is_empty() || rest.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let host = authority
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    host == "muziekweb.nl" || host == "www.muziekweb.nl"
}

fn validate_strictly_ascending_strs(label: &str, items: &[String]) -> Result<(), AtlasFormatError> {
    for pair in items.windows(2) {
        if pair[0] >= pair[1] {
            return Err(AtlasFormatError::InvalidJson(format!(
                "{label} must be strictly sorted without duplicates"
            )));
        }
    }
    Ok(())
}

fn validate_strictly_ascending_i64(label: &str, items: &[i64]) -> Result<(), AtlasFormatError> {
    for pair in items.windows(2) {
        if pair[0] >= pair[1] {
            return Err(AtlasFormatError::InvalidJson(format!(
                "{label} must be strictly ascending without duplicates"
            )));
        }
    }
    Ok(())
}

fn validate_role_index_list(
    label: &str,
    roles: &[usize],
    role_table_len: usize,
) -> Result<(), AtlasFormatError> {
    if roles.is_empty() {
        return Err(AtlasFormatError::InvalidJson(format!(
            "{label} role index list must be non-empty"
        )));
    }
    for &idx in roles {
        if idx >= role_table_len {
            return Err(AtlasFormatError::InvalidJson(format!(
                "{label} role index {idx} out of range (R len {role_table_len})"
            )));
        }
    }
    for pair in roles.windows(2) {
        if pair[0] >= pair[1] {
            return Err(AtlasFormatError::InvalidJson(format!(
                "{label} role indices must be strictly ascending without duplicates"
            )));
        }
    }
    Ok(())
}

fn validate_people_table(label: &str, people: &[PersonEntry]) -> Result<(), AtlasFormatError> {
    if people.len() > MAX_CREDITS_PARSE {
        return Err(AtlasFormatError::InvalidJson(format!(
            "{label} p length {} exceeds {MAX_CREDITS_PARSE}",
            people.len()
        )));
    }
    for pair in people.windows(2) {
        if pair[0].0 >= pair[1].0 {
            return Err(AtlasFormatError::InvalidJson(format!(
                "{label} p keys must be strictly ascending without duplicates"
            )));
        }
    }
    for (key, printed, others) in people {
        if key.is_empty() {
            return Err(AtlasFormatError::InvalidJson(format!(
                "{label} p key must be non-empty"
            )));
        }
        validate_strictly_ascending_strs(&format!("{label} p.others"), others)?;
        if others.iter().any(|o| o == printed) {
            return Err(AtlasFormatError::InvalidJson(format!(
                "{label} p.others must not repeat printed name"
            )));
        }
    }
    Ok(())
}

fn validate_derived_link(dl: &DerivedLink) -> Result<(), AtlasFormatError> {
    if dl.tier.trim().is_empty() {
        return Err(AtlasFormatError::InvalidJson(
            "derived link tier must be non-empty".into(),
        ));
    }
    let digits = dl
        .dc_id
        .strip_prefix("dm:")
        .or_else(|| dl.dc_id.strip_prefix("dr:"))
        .ok_or_else(|| {
            AtlasFormatError::InvalidJson(format!(
                "derived link dc_id '{}' must start with 'dm:' or 'dr:'",
                dl.dc_id
            ))
        })?;
    if !is_canonical_decimal(digits) || digits == "0" {
        return Err(AtlasFormatError::InvalidJson(format!(
            "derived link dc_id '{}' must have positive canonical decimal id",
            dl.dc_id
        )));
    }
    Ok(())
}

/// Strictly validate a compiled [`MbPart`] embedded in `AlbumRecord`
/// under the **canonical archive profile** (strict `deny_unknown_fields`,
/// canonical ordering, and corrupt-archive rejection of malformed §15 role
/// detail; for `HUB-SPEC.md` §12/§15 hub-acceptance semantics see
/// [`atlas_credits::validate_hub_part_bytes`]).
///
/// Note: per `HUB-SPEC.md` §12, MusicBrainz track lists (`l[i]`) MAY contain
/// repeated normalized titles (with distinct or repeated units).
pub fn validate_mb_part(part: &MbPart) -> Result<(), AtlasFormatError> {
    if part.format_version != FORMAT_VERSION {
        return Err(AtlasFormatError::InvalidJson(format!(
            "mb_p format_version {} != {FORMAT_VERSION}",
            part.format_version
        )));
    }
    if part.norm_version != NORM_VERSION {
        return Err(AtlasFormatError::InvalidJson(format!(
            "mb_p norm_version {} != {NORM_VERSION}",
            part.norm_version
        )));
    }
    validate_people_table("mb_p", &part.p)?;
    validate_strictly_ascending_strs("mb_p.a", &part.a)?;

    if part.l.len() > MAX_TRACKS_PARSE {
        return Err(AtlasFormatError::InvalidJson(format!(
            "mb_p l length {} exceeds {MAX_TRACKS_PARSE}",
            part.l.len()
        )));
    }
    for list in &part.l {
        if list.len() > MAX_TRACKS_PARSE {
            return Err(AtlasFormatError::InvalidJson(format!(
                "mb_p track list length {} exceeds {MAX_TRACKS_PARSE}",
                list.len()
            )));
        }
        for (_, unit) in list {
            if *unit < 0 {
                return Err(AtlasFormatError::InvalidJson(format!(
                    "mb_p track unit {unit} must be >= 0"
                )));
            }
        }
    }

    let p_len = part.p.len();
    let mut c_total = 0usize;
    for (code, entries) in &part.c {
        let Some(class) = RoleClass::from_code(code) else {
            return Err(AtlasFormatError::InvalidJson(format!(
                "mb_p.c invalid class code '{code}'"
            )));
        };
        if !class.is_studio() {
            return Err(AtlasFormatError::InvalidJson(format!(
                "mb_p.c non-studio class code '{code}'"
            )));
        }
        c_total = c_total.saturating_add(entries.len());
        if c_total > MAX_CREDITS_PARSE {
            return Err(AtlasFormatError::InvalidJson(format!(
                "mb_p.c entry count {c_total} exceeds {MAX_CREDITS_PARSE}"
            )));
        }
        for (p_idx, units) in entries {
            if *p_idx >= p_len {
                return Err(AtlasFormatError::InvalidJson(format!(
                    "mb_p.c person index {p_idx} out of range (p len {p_len})"
                )));
            }
            if units.is_empty() {
                return Err(AtlasFormatError::InvalidJson(
                    "mb_p.c units list must be non-empty".into(),
                ));
            }
            for &u in units {
                if u < 0 {
                    return Err(AtlasFormatError::InvalidJson(format!(
                        "mb_p.c unit {u} must be >= 0"
                    )));
                }
            }
            validate_strictly_ascending_i64("mb_p.c units", units)?;
        }
    }

    let mut prev_list_idx: Option<usize> = None;
    for (list_idx, row_map) in &part.r {
        if *list_idx >= part.l.len() {
            return Err(AtlasFormatError::InvalidJson(format!(
                "mb_p.r list index {list_idx} out of range (l len {})",
                part.l.len()
            )));
        }
        if let Some(prev) = prev_list_idx
            && *list_idx <= prev
        {
            return Err(AtlasFormatError::InvalidJson(
                "mb_p.r list indices must be strictly ascending".into(),
            ));
        }
        prev_list_idx = Some(*list_idx);
        let mut row_total = 0usize;
        for (code, entries) in row_map {
            let Some(class) = RoleClass::from_code(code) else {
                return Err(AtlasFormatError::InvalidJson(format!(
                    "mb_p.r invalid class code '{code}'"
                )));
            };
            if !class.is_studio() {
                return Err(AtlasFormatError::InvalidJson(format!(
                    "mb_p.r non-studio class code '{code}'"
                )));
            }
            row_total = row_total.saturating_add(entries.len());
            if row_total > MAX_CREDITS_PARSE {
                return Err(AtlasFormatError::InvalidJson(format!(
                    "mb_p.r row entries {row_total} exceeds {MAX_CREDITS_PARSE}"
                )));
            }
            let mut prev_p: Option<usize> = None;
            for &[p_idx] in entries {
                if p_idx >= p_len {
                    return Err(AtlasFormatError::InvalidJson(format!(
                        "mb_p.r person index {p_idx} out of range (p len {p_len})"
                    )));
                }
                if let Some(pp) = prev_p
                    && p_idx <= pp
                {
                    return Err(AtlasFormatError::InvalidJson(
                        "mb_p.r person indices must be strictly ascending".into(),
                    ));
                }
                prev_p = Some(p_idx);
            }
        }
    }

    let has_r = part.r_roles.is_some();
    if has_r != part.cr.is_some() || has_r != part.rr.is_some() {
        return Err(AtlasFormatError::InvalidJson(
            "mb_p R, cr, and rr must be all present or all absent".into(),
        ));
    }
    if let (Some(roles), Some(cr), Some(rr)) = (&part.r_roles, &part.cr, &part.rr) {
        if roles.len() > MAX_CREDITS_PARSE {
            return Err(AtlasFormatError::InvalidJson(format!(
                "mb_p.R length {} exceeds {MAX_CREDITS_PARSE}",
                roles.len()
            )));
        }
        validate_strictly_ascending_strs("mb_p.R", roles)?;
        validate_mb_role_map("mb_p.cr", &part.c, cr, roles.len())?;
        if rr.len() != part.r.len() {
            return Err(AtlasFormatError::InvalidJson(format!(
                "mb_p.rr length {} != r length {}",
                rr.len(),
                part.r.len()
            )));
        }
        for ((_, r_map), rr_map) in part.r.iter().zip(rr.iter()) {
            validate_mb_role_map("mb_p.rr", r_map, rr_map, roles.len())?;
        }
    }
    Ok(())
}

fn validate_mb_role_map<V>(
    label: &str,
    entries_map: &BTreeMap<String, Vec<V>>,
    role_map: &MbRoleMap,
    role_table_len: usize,
) -> Result<(), AtlasFormatError> {
    if entries_map.len() != role_map.len() || !entries_map.keys().eq(role_map.keys()) {
        return Err(AtlasFormatError::InvalidJson(format!(
            "{label} class keys do not match base credit map"
        )));
    }
    for (code, entries) in entries_map {
        let Some(role_lists) = role_map.get(code) else {
            return Err(AtlasFormatError::InvalidJson(format!(
                "{label} missing class '{code}'"
            )));
        };
        if role_lists.len() != entries.len() {
            return Err(AtlasFormatError::InvalidJson(format!(
                "{label}[{code}] length {} != entries length {}",
                role_lists.len(),
                entries.len()
            )));
        }
        for r_list in role_lists {
            validate_role_index_list(label, r_list, role_table_len)?;
        }
    }
    Ok(())
}

/// Strictly validate a compiled [`DiscogsPart`] embedded in
/// `AlbumRecord` under the **canonical archive profile** (strict
/// `deny_unknown_fields`, canonical ordering, unique titles per track list,
/// checked `ei`/`en` delta decoding and global release-ID uniqueness, and
/// corrupt-archive rejection of malformed §15 extensions; for `HUB-SPEC.md`
/// §12/§15 hub-acceptance semantics see [`atlas_credits::validate_hub_part_bytes`]).
pub fn validate_discogs_part(part: &DiscogsPart) -> Result<(), AtlasFormatError> {
    if part.format_version != FORMAT_VERSION {
        return Err(AtlasFormatError::InvalidJson(format!(
            "dc_p format_version {} != {FORMAT_VERSION}",
            part.format_version
        )));
    }
    if part.norm_version != NORM_VERSION {
        return Err(AtlasFormatError::InvalidJson(format!(
            "dc_p norm_version {} != {NORM_VERSION}",
            part.norm_version
        )));
    }
    validate_people_table("dc_p", &part.p)?;
    validate_strictly_ascending_strs("dc_p.a", &part.a)?;

    if part.t.len() > MAX_TRACKS_PARSE {
        return Err(AtlasFormatError::InvalidJson(format!(
            "dc_p t length {} exceeds {MAX_TRACKS_PARSE}",
            part.t.len()
        )));
    }
    for (list_idx, tlist) in part.t.iter().enumerate() {
        if tlist.len() > MAX_TRACKS_PARSE {
            return Err(AtlasFormatError::InvalidJson(format!(
                "dc_p track list length {} exceeds {MAX_TRACKS_PARSE}",
                tlist.len()
            )));
        }
        let mut seen_titles = HashSet::with_capacity(tlist.len());
        for title in tlist {
            if !seen_titles.insert(title.as_str()) {
                return Err(AtlasFormatError::InvalidJson(format!(
                    "dc_p.t[{list_idx}] contains repeated normalized title {title:?}"
                )));
            }
        }
    }

    if part.e.is_empty() {
        return Err(AtlasFormatError::InvalidJson(
            "dc_p.e must be non-empty".into(),
        ));
    }
    validate_edition_counts(part.e.iter().map(|&(_, _, c)| c))
        .map_err(|e| AtlasFormatError::InvalidJson(e.to_string()))?;

    let mut prev_pair: Option<(usize, usize)> = None;
    for &(t_idx, s_idx, count) in &part.e {
        if t_idx >= part.t.len() {
            return Err(AtlasFormatError::InvalidJson(format!(
                "dc_p.e t_idx {t_idx} out of range (t len {})",
                part.t.len()
            )));
        }
        if s_idx >= part.s.len() {
            return Err(AtlasFormatError::InvalidJson(format!(
                "dc_p.e s_idx {s_idx} out of range (s len {})",
                part.s.len()
            )));
        }
        if count == 0 {
            return Err(AtlasFormatError::InvalidJson(
                "dc_p.e edition count must be >= 1".into(),
            ));
        }
        let pair = (t_idx, s_idx);
        if let Some(prev) = prev_pair
            && pair <= prev
        {
            return Err(AtlasFormatError::InvalidJson(
                "dc_p.e (t_idx, s_idx) rows must be strictly ascending".into(),
            ));
        }
        prev_pair = Some(pair);
    }

    let p_len = part.p.len();
    for sheet in &part.s {
        let mut sheet_entries = 0usize;
        for (code, entries) in sheet {
            if RoleClass::from_code(code).is_none() {
                return Err(AtlasFormatError::InvalidJson(format!(
                    "dc_p.s invalid class code '{code}'"
                )));
            }
            sheet_entries = sheet_entries.saturating_add(entries.len());
            if sheet_entries > MAX_CREDITS_PARSE {
                return Err(AtlasFormatError::InvalidJson(format!(
                    "dc_p.s sheet entries {sheet_entries} exceeds {MAX_CREDITS_PARSE}"
                )));
            }
            for (p_idx, places_opt) in entries {
                if *p_idx >= p_len {
                    return Err(AtlasFormatError::InvalidJson(format!(
                        "dc_p.s person index {p_idx} out of range (p len {p_len})"
                    )));
                }
                if let Some(places) = places_opt {
                    if places.is_empty() {
                        return Err(AtlasFormatError::InvalidJson(
                            "dc_p.s places list must be non-empty when present".into(),
                        ));
                    }
                    for &pl in places {
                        if pl < -1 {
                            return Err(AtlasFormatError::InvalidJson(format!(
                                "dc_p.s place {pl} must be >= -1"
                            )));
                        }
                    }
                    validate_strictly_ascending_i64("dc_p.s places", places)?;
                }
            }
        }
    }

    // Verify every non-negative track place referenced by an edition row fits in `t[t_idx]`.
    for &(t_idx, s_idx, _) in &part.e {
        let t_len = part.t[t_idx].len() as i64;
        for entries in part.s[s_idx].values() {
            for (_, places_opt) in entries {
                if let Some(places) = places_opt {
                    for &pl in places {
                        if pl >= t_len {
                            return Err(AtlasFormatError::InvalidJson(format!(
                                "dc_p.s[{s_idx}] place {pl} out of range for t[{t_idx}] len {t_len}"
                            )));
                        }
                    }
                }
            }
        }
    }

    if part.r_roles.is_some() != part.sr.is_some() {
        return Err(AtlasFormatError::InvalidJson(
            "dc_p R and sr must both be present or both absent".into(),
        ));
    }
    if let (Some(roles), Some(sr)) = (&part.r_roles, &part.sr) {
        if roles.len() > MAX_CREDITS_PARSE {
            return Err(AtlasFormatError::InvalidJson(format!(
                "dc_p.R length {} exceeds {MAX_CREDITS_PARSE}",
                roles.len()
            )));
        }
        validate_strictly_ascending_strs("dc_p.R", roles)?;
        if sr.len() != part.s.len() {
            return Err(AtlasFormatError::InvalidJson(format!(
                "dc_p.sr length {} != s length {}",
                sr.len(),
                part.s.len()
            )));
        }
        for (sheet, role_sheet) in part.s.iter().zip(sr.iter()) {
            validate_mb_role_map("dc_p.sr", sheet, role_sheet, roles.len())?;
        }
    }

    if part.ei.is_some() != part.en.is_some() {
        return Err(AtlasFormatError::InvalidJson(
            "dc_p ei and en must both be present or both absent".into(),
        ));
    }
    if let (Some(ei), Some(en)) = (&part.ei, &part.en) {
        let counts: Vec<u64> = part.e.iter().map(|&(_, _, c)| c).collect();
        validate_edition_identity_deltas(&counts, ei, en)
            .map_err(|msg| AtlasFormatError::InvalidJson(format!("dc_p {msg}")))?;
    }
    Ok(())
}

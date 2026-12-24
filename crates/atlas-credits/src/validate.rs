//! Full `HUB-SPEC.md` §12 and §15.4 hub-acceptance validator.
//!
//! Unlike the canonical archive profile in `atlas-format` (which uses
//! `deny_unknown_fields` and rejects corrupt compiled shards outright), a
//! conforming hub validates each independently framed part per `HUB-SPEC.md`:
//!
//! - **§12 base acceptance (strict on bytes and tokens):** valid UTF-8, no
//!   byte-order mark, top-level JSON object (JSON whitespace allowed around it),
//!   no lone surrogates, no duplicate object keys (after unescaping), signed
//!   64-bit integer tokens everywhere (including inside unknown fields: no
//!   fractions, exponents, negative zero, or integers outside `i64::MIN..=i64::MAX`),
//!   required fields present, versions `1`/`1`, exact entry shapes (including on
//!   unknown class codes and unused sheets), unique keys in `p`, in-range
//!   references, positive edition counts summing within `u64`, and no repeated
//!   titles within a Discogs track list (`t[i]`). Unknown top-level fields are
//!   ignored after §12 token checks.
//! - **§15.4 optional extension isolation:** after §12 passes, each optional
//!   extension group (`R`+`sr` and `ei`+`en` on Discogs; `R`+`cr`+`rr` on
//!   MusicBrainz) is validated independently. A malformed extension group is
//!   dropped and reported in [`HubPartValidation::dropped_extensions`] while the
//!   base part and any sound sibling extension group stay valid.

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use thiserror::Error;

use crate::{
    DiscogsSheet, FORMAT_VERSION, MbRecordingEntry, MbReleaseRowEntry, MbRoleMap, NORM_VERSION,
    PersonEntry,
};

/// Kind of `HUB-SPEC.md` credit part document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HubPartKind {
    Discogs,
    MusicBrainz,
}

/// Outcome of validating a `HUB-SPEC.md` §12/§15 part document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubPartValidation {
    /// `true` when the §15.1 / §15.2 role-detail extension group (`R`+`sr` or
    /// `R`+`cr`+`rr`) is present and valid.
    pub role_detail_valid: bool,
    /// `true` when the §15.3 Discogs edition-identity extension group
    /// (`ei`+`en`) is present and valid (always `false` for MusicBrainz).
    pub edition_identity_valid: bool,
    /// Diagnostics for any §15.4 malformed optional extension groups dropped
    /// independently without rejecting the part.
    pub dropped_extensions: Vec<String>,
}

/// Errors that reject a part outright under `HUB-SPEC.md` §12.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum HubValidationError {
    #[error("invalid JSON or §12 token rule: {0}")]
    Json(String),
    #[error("unsupported version: format_version={format_version}, norm_version={norm_version}")]
    UnsupportedVersion {
        format_version: i64,
        norm_version: i64,
    },
    #[error("invalid §12 schema or reference: {0}")]
    InvalidPart(String),
}

type ExtCheck<T> = Result<T, String>;

struct HubTokenSeed;

impl<'de> DeserializeSeed<'de> for HubTokenSeed {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(HubTokenVisitor)
    }
}

struct HubTokenVisitor;

impl<'de> Visitor<'de> for HubTokenVisitor {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HUB-SPEC §12 JSON value with unique keys and signed 64-bit integers")
    }

    fn visit_bool<E>(self, _: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_i64<E>(self, _: i64) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E: de::Error>(self, n: u64) -> Result<(), E> {
        i64::try_from(n)
            .map(|_| ())
            .map_err(|_| E::custom("integer outside signed 64-bit range"))
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
        Err(E::custom(
            "non-integer, negative zero, exponent, or out-of-range number",
        ))
    }

    fn visit_str<E>(self, _: &str) -> Result<(), E> {
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while seq.next_element_seed(HubTokenSeed)?.is_some() {}
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut seen = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !seen.insert(key) {
                return Err(de::Error::custom("duplicate object member name"));
            }
            map.next_value_seed(HubTokenSeed)?;
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct HubDiscogsBase {
    format_version: i64,
    norm_version: i64,
    p: Vec<PersonEntry>,
    t: Vec<Vec<String>>,
    s: Vec<DiscogsSheet>,
    e: Vec<(usize, usize, u64)>,
    #[allow(dead_code)]
    a: Vec<String>,
}

#[derive(Deserialize)]
struct HubMbBase {
    format_version: i64,
    norm_version: i64,
    p: Vec<PersonEntry>,
    l: Vec<Vec<(String, i64)>>,
    c: BTreeMap<String, Vec<MbRecordingEntry>>,
    r: Vec<MbReleaseRowEntry>,
    #[allow(dead_code)]
    a: Vec<String>,
}

#[derive(Deserialize)]
struct DiscogsRolesExt {
    #[serde(rename = "R")]
    names: Vec<String>,
    sr: Vec<MbRoleMap>,
}

#[derive(Deserialize)]
struct MbRolesExt {
    #[serde(rename = "R")]
    names: Vec<String>,
    cr: MbRoleMap,
    rr: Vec<MbRoleMap>,
}

#[derive(Deserialize)]
struct DiscogsIdentityExt {
    ei: Vec<Vec<i64>>,
    en: Vec<i64>,
}

/// Validate raw UTF-8 JSON bytes of a Discogs or MusicBrainz part against the
/// full `HUB-SPEC.md` §12 and §15.4 hub-acceptance rules.
pub fn validate_hub_part_bytes(
    kind: HubPartKind,
    bytes: &[u8],
) -> Result<HubPartValidation, HubValidationError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|e| HubValidationError::Json(format!("invalid UTF-8: {e}")))?;

    // Reject BOM (0xEF 0xBB 0xBF is not JSON whitespace) and non-object roots
    // (such as positional JSON arrays, which serde struct deserializers accept).
    let first_non_ws = bytes
        .iter()
        .copied()
        .find(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'));
    if first_non_ws != Some(b'{') {
        return Err(HubValidationError::Json(
            "part must be a UTF-8 JSON object without BOM".into(),
        ));
    }

    // §12 token pass: duplicate member names (after unescaping), lone
    // surrogates, trailing data, and signed 64-bit integer tokens everywhere
    // (including inside unknown fields).
    let mut de = serde_json::Deserializer::from_str(text);
    HubTokenSeed
        .deserialize(&mut de)
        .map_err(|e| HubValidationError::Json(e.to_string()))?;
    de.end()
        .map_err(|e| HubValidationError::Json(e.to_string()))?;

    let mut fields: serde_json::Map<String, Value> =
        serde_json::from_str(text).map_err(|e| HubValidationError::Json(e.to_string()))?;

    let mut dropped_extensions = Vec::new();
    match kind {
        HubPartKind::Discogs => {
            let base: HubDiscogsBase = serde_json::from_str(text)
                .map_err(|e| HubValidationError::InvalidPart(e.to_string()))?;
            validate_discogs_base(&base)?;

            let role_detail_valid = validate_extension_group(
                &mut fields,
                &["R", "sr"],
                "discogs role detail",
                &mut dropped_extensions,
                |v| validate_discogs_roles(v, &base),
            );
            let edition_identity_valid = validate_extension_group(
                &mut fields,
                &["ei", "en"],
                "discogs edition identity",
                &mut dropped_extensions,
                |v| validate_discogs_identity(v, &base),
            );

            Ok(HubPartValidation {
                role_detail_valid,
                edition_identity_valid,
                dropped_extensions,
            })
        }
        HubPartKind::MusicBrainz => {
            let base: HubMbBase = serde_json::from_str(text)
                .map_err(|e| HubValidationError::InvalidPart(e.to_string()))?;
            validate_mb_base(&base)?;

            let role_detail_valid = validate_extension_group(
                &mut fields,
                &["R", "cr", "rr"],
                "musicbrainz role detail",
                &mut dropped_extensions,
                |v| validate_mb_roles(v, &base),
            );

            Ok(HubPartValidation {
                role_detail_valid,
                edition_identity_valid: false,
                dropped_extensions,
            })
        }
    }
}

fn validate_common_base(
    format_version: i64,
    norm_version: i64,
    people: &[PersonEntry],
) -> Result<(), HubValidationError> {
    if format_version != i64::from(FORMAT_VERSION) || norm_version != i64::from(NORM_VERSION) {
        return Err(HubValidationError::UnsupportedVersion {
            format_version,
            norm_version,
        });
    }
    let mut seen_keys = HashSet::with_capacity(people.len());
    for (key, _, _) in people {
        if !seen_keys.insert(key.as_str()) {
            return Err(HubValidationError::InvalidPart(format!(
                "duplicate person key {key:?}"
            )));
        }
    }
    Ok(())
}

fn validate_discogs_base(base: &HubDiscogsBase) -> Result<(), HubValidationError> {
    validate_common_base(base.format_version, base.norm_version, &base.p)?;

    for (list_idx, titles) in base.t.iter().enumerate() {
        let mut seen_titles = HashSet::with_capacity(titles.len());
        for title in titles {
            if !seen_titles.insert(title.as_str()) {
                return Err(HubValidationError::InvalidPart(format!(
                    "repeated title {title:?} in Discogs track list {list_idx}"
                )));
            }
        }
    }

    let p_len = base.p.len();
    for (sheet_idx, sheet) in base.s.iter().enumerate() {
        for (code, entries) in sheet {
            for &(person_idx, _) in entries {
                if person_idx >= p_len {
                    return Err(HubValidationError::InvalidPart(format!(
                        "s[{sheet_idx}][{code:?}] person index {person_idx} out of range \
                         (p len {p_len})"
                    )));
                }
            }
        }
    }

    let max_row = i64::MAX as u64;
    let mut total = 0u64;
    for &(t_idx, s_idx, count) in &base.e {
        if t_idx >= base.t.len() {
            return Err(HubValidationError::InvalidPart(format!(
                "e t_idx {t_idx} out of range (t len {})",
                base.t.len()
            )));
        }
        if s_idx >= base.s.len() {
            return Err(HubValidationError::InvalidPart(format!(
                "e s_idx {s_idx} out of range (s len {})",
                base.s.len()
            )));
        }
        if count == 0 || count > max_row {
            return Err(HubValidationError::InvalidPart(format!(
                "e edition count {count} outside 1..={max_row}"
            )));
        }
        total = total.checked_add(count).ok_or_else(|| {
            HubValidationError::InvalidPart("edition counts sum exceeds 2^64 - 1".into())
        })?;
    }
    Ok(())
}

fn validate_mb_base(base: &HubMbBase) -> Result<(), HubValidationError> {
    validate_common_base(base.format_version, base.norm_version, &base.p)?;

    let p_len = base.p.len();
    for (code, entries) in &base.c {
        for &(person_idx, _) in entries {
            if person_idx >= p_len {
                return Err(HubValidationError::InvalidPart(format!(
                    "c[{code:?}] person index {person_idx} out of range (p len {p_len})"
                )));
            }
        }
    }

    for (list_idx, credits) in &base.r {
        if *list_idx >= base.l.len() {
            return Err(HubValidationError::InvalidPart(format!(
                "r list index {list_idx} out of range (l len {})",
                base.l.len()
            )));
        }
        for (code, entries) in credits {
            for &[person_idx] in entries {
                if person_idx >= p_len {
                    return Err(HubValidationError::InvalidPart(format!(
                        "r[{list_idx}][{code:?}] person index {person_idx} out of range \
                         (p len {p_len})"
                    )));
                }
            }
        }
    }
    Ok(())
}

fn validate_extension_group(
    fields: &mut serde_json::Map<String, Value>,
    keys: &[&str],
    label: &str,
    dropped: &mut Vec<String>,
    check: impl FnOnce(Value) -> ExtCheck<()>,
) -> bool {
    let mut subset = serde_json::Map::new();
    for &key in keys {
        if let Some(val) = fields.remove(key) {
            subset.insert(key.to_owned(), val);
        }
    }
    if subset.is_empty() {
        return false;
    }
    if subset.len() != keys.len() {
        dropped.push(format!("{label} dropped: partial extension group present"));
        return false;
    }
    match check(Value::Object(subset)) {
        Ok(()) => true,
        Err(reason) => {
            dropped.push(format!("{label} dropped: {reason}"));
            false
        }
    }
}

fn validate_role_dictionary(names: &[String]) -> ExtCheck<()> {
    for pair in names.windows(2) {
        if pair[0] >= pair[1] {
            return Err("R role strings must be strictly ascending without duplicates".into());
        }
    }
    Ok(())
}

fn validate_parallel_role_map<T>(
    base_map: &BTreeMap<String, Vec<T>>,
    role_map: &MbRoleMap,
    role_len: usize,
) -> ExtCheck<()> {
    if !base_map.keys().eq(role_map.keys()) {
        return Err("role map class codes differ from base entries".into());
    }
    for (code, entries) in base_map {
        let Some(role_lists) = role_map.get(code) else {
            return Err(format!("missing role map class {code:?}"));
        };
        if role_lists.len() != entries.len() {
            return Err(format!(
                "role map class {code:?} length {} != base entries length {}",
                role_lists.len(),
                entries.len()
            ));
        }
        for ids in role_lists {
            let Some(&last) = ids.last() else {
                return Err(format!("empty role index list in class {code:?}"));
            };
            if last >= role_len || !ids.windows(2).all(|w| w[0] < w[1]) {
                return Err(format!(
                    "unsorted, repeated, or out-of-range role index in class {code:?}"
                ));
            }
        }
    }
    Ok(())
}

fn validate_discogs_roles(value: Value, base: &HubDiscogsBase) -> ExtCheck<()> {
    let ext: DiscogsRolesExt =
        serde_json::from_value(value).map_err(|e| format!("invalid R/sr shape: {e}"))?;
    validate_role_dictionary(&ext.names)?;
    if ext.sr.len() != base.s.len() {
        return Err(format!(
            "sr length {} != s length {}",
            ext.sr.len(),
            base.s.len()
        ));
    }
    for (sheet, role_sheet) in base.s.iter().zip(&ext.sr) {
        validate_parallel_role_map(sheet, role_sheet, ext.names.len())?;
    }
    Ok(())
}

fn validate_mb_roles(value: Value, base: &HubMbBase) -> ExtCheck<()> {
    let ext: MbRolesExt =
        serde_json::from_value(value).map_err(|e| format!("invalid R/cr/rr shape: {e}"))?;
    validate_role_dictionary(&ext.names)?;
    validate_parallel_role_map(&base.c, &ext.cr, ext.names.len())?;
    if ext.rr.len() != base.r.len() {
        return Err(format!(
            "rr length {} != r length {}",
            ext.rr.len(),
            base.r.len()
        ));
    }
    for ((_, r_map), rr_map) in base.r.iter().zip(&ext.rr) {
        validate_parallel_role_map(r_map, rr_map, ext.names.len())?;
    }
    Ok(())
}

/// Decode and validate §15.3 delta-coded `ei`/`en` release IDs:
/// positive deltas, checked signed 64-bit running sums (`1..=i64::MAX`), and
/// global uniqueness across every `ei` row and `en`.
pub fn validate_edition_identity_deltas(
    edition_counts: &[u64],
    ei: &[Vec<i64>],
    en: &[i64],
) -> ExtCheck<()> {
    if ei.len() != edition_counts.len() {
        return Err(format!(
            "ei length {} != e length {}",
            ei.len(),
            edition_counts.len()
        ));
    }
    let mut seen_ids = HashSet::new();
    let mut decode_row = |label: &str, deltas: &[i64]| -> ExtCheck<()> {
        let mut cur = 0i64;
        for &delta in deltas {
            if delta <= 0 {
                return Err(format!("{label} delta {delta} must be >= 1"));
            }
            cur = cur
                .checked_add(delta)
                .ok_or_else(|| format!("{label} delta running sum overflows i64"))?;
            if !seen_ids.insert(cur) {
                return Err(format!("duplicate release ID {cur} across ei/en"));
            }
        }
        Ok(())
    };

    for (idx, (deltas, &count)) in ei.iter().zip(edition_counts).enumerate() {
        if deltas.len() as u64 != count {
            return Err(format!(
                "ei[{idx}] length {} != edition count {count}",
                deltas.len()
            ));
        }
        decode_row("ei", deltas)?;
    }
    decode_row("en", en)?;
    Ok(())
}

fn validate_discogs_identity(value: Value, base: &HubDiscogsBase) -> ExtCheck<()> {
    let ext: DiscogsIdentityExt =
        serde_json::from_value(value).map_err(|e| format!("invalid ei/en shape: {e}"))?;
    let counts: Vec<u64> = base.e.iter().map(|&(_, _, c)| c).collect();
    validate_edition_identity_deltas(&counts, &ext.ei, &ext.en)
}

//! Display-only 1-album person deduplication between MusicBrainz and Discogs
//! credit parts (`mb_vs_dc` ONLY).
//!
//! Never merges two Discogs IDs (`dc_vs_dc`) or two MusicBrainz IDs (`mb_vs_mb`),
//! and never mutates stored wire records.

use std::collections::{BTreeMap, BTreeSet};

use crate::{DiscogsPart, MbPart};

/// Single-album display-only mapping from unlinked Discogs numeric artist IDs
/// to MusicBrainz artist MBIDs matched by exact canonical printed name.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DisplayDedupMap {
    dc_to_mb: BTreeMap<String, String>,
}

impl DisplayDedupMap {
    /// Resolve `key` to its display-merged MBID if mapped, otherwise return `key`.
    pub fn resolve<'a>(&'a self, key: &'a str) -> &'a str {
        self.dc_to_mb.get(key).map_or(key, String::as_str)
    }

    /// Borrow the underlying `unlinked_dc_id -> mbid` map.
    pub fn mapping(&self) -> &BTreeMap<String, String> {
        &self.dc_to_mb
    }

    /// Number of merged `(unlinked_dc_id -> mbid)` pairs.
    pub fn len(&self) -> usize {
        self.dc_to_mb.len()
    }

    /// Returns `true` when no pairs were merged.
    pub fn is_empty(&self) -> bool {
        self.dc_to_mb.is_empty()
    }
}

/// Returns `true` when `key` is a 36-character hyphenated RFC 4122 UUID
/// (`xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`, case-insensitive ASCII hex).
pub fn is_mbid(key: &str) -> bool {
    let b = key.as_bytes();
    if b.len() != 36 || b[8] != b'-' || b[13] != b'-' || b[18] != b'-' || b[23] != b'-' {
        return false;
    }
    b.iter()
        .enumerate()
        .all(|(idx, &ch)| matches!(idx, 8 | 13 | 18 | 23) || ch.is_ascii_hexdigit())
}

/// Compute 1-album display-only `mb_vs_dc` exact canonical printed-name dedup.
///
/// Safety invariants:
/// - Matches ONLY a MusicBrainz UUID present in `mb_part.p` against a non-UUID
///   unlinked Discogs key (numeric Discogs ID or plain-name key) in `dc_part.p`.
/// - Recognizes UUID-shaped keys case-insensitively so uppercase hex UUIDs are
///   never treated as unlinked Discogs keys or collapsed into another UUID.
/// - Never collapses two distinct MB UUIDs (`mb_vs_mb`), even across opposite parts.
/// - Never collapses two Discogs keys (`dc_vs_dc`).
/// - Uses canonical printed names as stored (never re-stripping a
///   Discogs numbering suffix a second time from already-cleaned names).
/// - Requires strict 1-to-1 uniqueness on the trimmed printed name on both sides.
/// - Refuses to map into an MB UUID that is already present in `dc_part.p` (which
///   would indirectly merge two distinct Discogs artists on the same album).
pub fn compute_display_dedup(
    mb_part: Option<&MbPart>,
    dc_part: Option<&DiscogsPart>,
) -> DisplayDedupMap {
    let (Some(mb), Some(dc)) = (mb_part, dc_part) else {
        return DisplayDedupMap::default();
    };

    let mut mb_by_name: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
    for (key, printed, _) in &mb.p {
        if !is_mbid(key) {
            continue;
        }
        let name = printed.trim();
        if !name.is_empty() {
            mb_by_name
                .entry(name.to_owned())
                .or_default()
                .insert(key.as_str());
        }
    }

    let mut dc_existing_mbids: BTreeSet<String> = BTreeSet::new();
    let mut dc_unlinked_by_name: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
    for (key, printed, _) in &dc.p {
        if key.is_empty() {
            continue;
        }
        if is_mbid(key) {
            dc_existing_mbids.insert(key.to_ascii_lowercase());
            continue;
        }
        let name = printed.trim();
        if !name.is_empty() {
            dc_unlinked_by_name
                .entry(name.to_owned())
                .or_default()
                .insert(key.as_str());
        }
    }

    let mut dc_to_mb = BTreeMap::new();
    for (printed_name, mb_keys) in mb_by_name {
        if mb_keys.len() != 1 {
            continue;
        }
        let Some(&mb_key) = mb_keys.iter().next() else {
            continue;
        };
        if dc_existing_mbids.contains(&mb_key.to_ascii_lowercase()) {
            continue;
        }
        let Some(dc_keys) = dc_unlinked_by_name.get(&printed_name) else {
            continue;
        };
        if dc_keys.len() != 1 {
            continue;
        }
        if let Some(&dc_key) = dc_keys.iter().next() {
            dc_to_mb.insert(dc_key.to_owned(), mb_key.to_owned());
        }
    }

    DisplayDedupMap { dc_to_mb }
}

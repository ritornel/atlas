//! Deterministic derived MB <-> Discogs album linker with optional
//! `--link-overrides` deny/force support, global 1:1 uniqueness enforcement,
//! and per-gate telemetry.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;

use atlas_credits::is_canonical_decimal;
use atlas_credits::normalise::normalise_title;
use atlas_credits::roles::RoleClass;
use atlas_format::dur_ds::parse_uuid_bytes;
use atlas_format::normalize::norm_unicode;
use atlas_format::records::DerivedLink;
use serde::{Deserialize, Serialize};

use crate::builders::link_steps::{DcCredit, LinkSteps, StepLink};
use crate::code_link_verdicts::Verdict;
use crate::error::CompilerError;
use crate::frag_io::{get_str, get_u32, put_str, put_u32};
use crate::helpers::{read_exact_or_clean_eof, strip_discogs_disambig};
use crate::lookups::SharedLookups;
use crate::pg::{PgClient, parse_pg_text_array};

/// Automated derived-link provenance tier label.
pub const TIER_EXACT_TITLE_TRACKS: &str = "m1_exact_title_tracks";
/// The same for a link of `link_steps`, before the letter of its step.
pub const TIER_LINK_STEP: &str = "link_step_";
/// Manual override forced-link provenance tier label.
pub const TIER_OVERRIDE_FORCE: &str = "override_force";

/// Maximum permitted per-track duration discrepancy (ms) when both sides have
/// non-zero durations.
pub const MAX_TRACK_DUR_DIFF_MS: u32 = 3_000;

/// Exact 11 version words requiring strict set parity between MB and Discogs
/// album titles before accepting a derived link.
pub const VERSION_WORDS: &[&str] = &[
    "live",
    "instrumental",
    "remix",
    "acoustic",
    "demo",
    "karaoke",
    "commentary",
    "unplugged",
    "concert",
    "session",
    "tribute",
];

const N_DERIVED_BUCKETS: usize = 16;

/// JSON schema for `--link-overrides <path>`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkOverridesJson {
    #[serde(default)]
    deny: Vec<[String; 2]>,
    #[serde(default)]
    force: Vec<[String; 2]>,
}

/// Validated override rules for derived MB <-> Discogs links.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LinkOverrides {
    pub deny: BTreeSet<(String, String)>,
    pub force: Vec<(String, String)>,
}

impl LinkOverrides {
    /// Load and validate a `--link-overrides` JSON file.
    pub fn load_file(path: &Path) -> Result<Self, CompilerError> {
        let raw = fs::read_to_string(path)
            .map_err(|e| CompilerError::io(path.display().to_string(), e))?;
        Self::from_json_str(&raw)
    }

    /// Parse and validate a `--link-overrides` JSON payload.
    pub fn from_json_str(raw: &str) -> Result<Self, CompilerError> {
        let parsed: LinkOverridesJson = serde_json::from_str(raw)
            .map_err(|e| CompilerError::InvalidArgs(format!("invalid link-overrides JSON: {e}")))?;
        let mut deny = BTreeSet::new();
        for [mb, dc] in parsed.deny {
            validate_override_pair("deny", &mb, &dc)?;
            deny.insert((mb, dc));
        }
        let mut force = Vec::with_capacity(parsed.force.len());
        for [mb, dc] in parsed.force {
            validate_override_pair("force", &mb, &dc)?;
            force.push((mb, dc));
        }
        let overrides = Self { deny, force };
        validate_overrides_conflicts(&overrides)?;
        Ok(overrides)
    }
}

fn validate_override_pair(kind: &str, mb: &str, dc: &str) -> Result<(), CompilerError> {
    let valid_mb = mb
        .strip_prefix("m:")
        .is_some_and(|rest| parse_uuid_bytes(rest).is_ok());
    if !valid_mb {
        return Err(CompilerError::InvalidArgs(format!(
            "link-overrides {kind} left key '{mb}' must be 'm:<canonical-lowercase-uuid>'"
        )));
    }
    let valid_dc = dc
        .strip_prefix("dm:")
        .or_else(|| dc.strip_prefix("dr:"))
        .is_some_and(|rest| {
            is_canonical_decimal(rest) && rest != "0" && rest.parse::<u32>().is_ok()
        });
    if !valid_dc {
        return Err(CompilerError::InvalidArgs(format!(
            "link-overrides {kind} right key '{dc}' must be 'dm:<id>' or 'dr:<id>' \
             with a canonical positive u32 id"
        )));
    }
    Ok(())
}

fn validate_overrides_conflicts(overrides: &LinkOverrides) -> Result<(), CompilerError> {
    for (mb, dc) in &overrides.deny {
        validate_override_pair("deny", mb, dc)?;
    }
    let mut forced_mb: HashSet<&str> = HashSet::with_capacity(overrides.force.len());
    let mut forced_dc: HashSet<&str> = HashSet::with_capacity(overrides.force.len());
    for (mb, dc) in &overrides.force {
        validate_override_pair("force", mb, dc)?;
        if overrides.deny.contains(&(mb.clone(), dc.clone())) {
            return Err(CompilerError::InvalidArgs(format!(
                "link-overrides conflict: pair ({mb}, {dc}) is both forced and denied"
            )));
        }
        if !forced_mb.insert(mb.as_str()) {
            return Err(CompilerError::InvalidArgs(format!(
                "link-overrides conflict: MB album '{mb}' appears in multiple force entries"
            )));
        }
        if !forced_dc.insert(dc.as_str()) {
            return Err(CompilerError::InvalidArgs(format!(
                "link-overrides conflict: Discogs target '{dc}' appears in multiple force entries"
            )));
        }
    }
    Ok(())
}

/// Source-population and explicit-crosswalk sets used to validate `force`
/// override endpoints before accepting them.
#[derive(Debug, Default, Clone)]
pub struct OverrideValidationContext {
    pub existing_mb_keys: HashSet<String>,
    pub existing_dc_keys: HashSet<String>,
    pub crosswalk_linked_mb_keys: HashSet<String>,
    pub crosswalk_linked_dc_keys: HashSet<String>,
}

/// One unlinked album candidate participating in the derived-link pre-pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivedCandidate {
    /// `"m:<rg_gid>"`, `"dm:<mid>"`, or `"dr:<rid>"`.
    pub album_key: String,
    pub artist: String,
    pub title: String,
    pub track_titles: Vec<String>,
    pub track_durs_ms: Vec<Option<u32>>,
}

/// Exact telemetry counts for the derived linker.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DerivedLinksSummary {
    pub unlinked_mb_candidates: u64,
    pub unlinked_dc_master_candidates: u64,
    pub unlinked_dc_standalone_candidates: u64,
    pub shared_key_groups: u64,
    pub per_key_one_to_one_pairs: u64,
    pub rejected_ambiguous_key: u64,
    pub rejected_global_non_unique: u64,
    pub rejected_override_deny: u64,
    /// Refused by a `--code-link-verdicts` row.
    #[serde(default)]
    pub rejected_by_reader: u64,
    pub rejected_track_count: u64,
    pub rejected_version_word: u64,
    pub rejected_track_titles: u64,
    pub rejected_duration_conflict: u64,
    pub rejected_single_track_no_duration: u64,
    pub accepted_auto_dm: u64,
    pub accepted_auto_dr: u64,
    pub accepted_override_force: u64,
    /// Links by step (`link_steps`), which the counts above and below include.
    #[serde(default)]
    pub accepted_by_step: BTreeMap<char, u64>,
    pub total_accepted: u64,
    /// Number of derived-linked MB RGs that gained at least one new studio credit
    /// class (`p`, `w`, `l`, `r`, `m`) absent from `mb_p`.
    pub derived_albums_gaining_any_studio_class: u64,
    /// Per studio class (`p`, `w`, `l`, `r`, `m`): count of derived-linked
    /// MB RGs where `dc_p` fills that class and `mb_p` does not.
    pub net_new_studio_credit_classes_gained: BTreeMap<String, u64>,
}

impl DerivedLinksSummary {
    pub fn record_studio_gain(
        &mut self,
        mb_p: Option<&atlas_credits::MbPart>,
        dc_p: Option<&atlas_credits::DiscogsPart>,
    ) {
        let Some(dc) = dc_p else {
            return;
        };
        let mut gained_any = false;
        for class in RoleClass::STUDIO {
            let code = class.code();
            let dc_has =
                dc.s.iter()
                    .any(|sheet| sheet.get(code).is_some_and(|v| !v.is_empty()));
            if !dc_has {
                continue;
            }
            let mb_has = mb_p.is_some_and(|mb| {
                mb.c.get(code).is_some_and(|v| !v.is_empty())
                    || mb
                        .r
                        .iter()
                        .any(|(_, row)| row.get(code).is_some_and(|v| !v.is_empty()))
            });
            if !mb_has {
                gained_any = true;
                *self
                    .net_new_studio_credit_classes_gained
                    .entry(code.to_owned())
                    .or_insert(0) += 1;
            }
        }
        if gained_any {
            self.derived_albums_gaining_any_studio_class += 1;
        }
    }
}

/// Accepted derived MB <-> Discogs links indexed for O(1) routing during build.
#[derive(Debug, Default, Clone)]
pub struct DerivedLinksMap {
    /// `"m:<rg_gid>" -> DerivedLink { tier, dc_id }`
    pub mb_to_link: HashMap<String, DerivedLink>,
    /// `master_id -> "m:<rg_gid>"`
    pub dc_master_to_mb_key: HashMap<u32, String>,
    /// `release_id -> "m:<rg_gid>"`
    pub dc_rel_to_mb_key: HashMap<u32, String>,
    /// Those of them that `link_steps` made, by album.
    pub step_links: Vec<StepLink>,
    pub summary: DerivedLinksSummary,
}

impl DerivedLinksMap {
    pub(super) fn add_step_link(&mut self, link: StepLink) {
        let mb_key = format!("m:{}", link.rg_gid);
        let tier = format!("{TIER_LINK_STEP}{}", link.step.to_ascii_lowercase());
        self.insert_accepted(mb_key, link.entry.clone(), &tier);
        let by_kind = if link.entry.starts_with("dm:") {
            &mut self.summary.accepted_auto_dm
        } else {
            &mut self.summary.accepted_auto_dr
        };
        *by_kind += 1;
        *self.summary.accepted_by_step.entry(link.step).or_default() += 1;
        self.summary.total_accepted += 1;
        self.step_links.push(link);
    }

    fn insert_accepted(&mut self, mb_key: String, dc_key: String, tier: &str) {
        if let Some(rest) = dc_key.strip_prefix("dm:")
            && let Ok(mid) = rest.parse::<u32>()
        {
            self.dc_master_to_mb_key.insert(mid, mb_key.clone());
        } else if let Some(rest) = dc_key.strip_prefix("dr:")
            && let Ok(rid) = rest.parse::<u32>()
        {
            self.dc_rel_to_mb_key.insert(rid, mb_key.clone());
        }
        self.mb_to_link.insert(
            mb_key,
            DerivedLink {
                tier: tier.to_owned(),
                dc_id: dc_key,
            },
        );
    }
}

/// Exact `(artist, title)` lookup key (`norm_unicode(artist) + 0x1F + norm_unicode(title)`).
/// Strictly NO subtitle stripping or parenthetical stripping.
pub fn exact_derived_key(artist: &str, title: &str) -> Option<Vec<u8>> {
    let na = norm_unicode(artist);
    let nt = norm_unicode(title);
    if na.is_empty() || nt.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(na.len() + 1 + nt.len());
    out.extend_from_slice(na.as_bytes());
    out.push(0x1F);
    out.extend_from_slice(nt.as_bytes());
    Some(out)
}

/// Extract the set of exact whole-word version markers present in `title`.
pub fn extract_version_words(title: &str) -> BTreeSet<&'static str> {
    let mut found = BTreeSet::new();
    for token in title.split(|c: char| !c.is_alphanumeric()) {
        if token.is_empty() {
            continue;
        }
        let lower = token.to_ascii_lowercase();
        for &vw in VERSION_WORDS {
            if lower == vw {
                found.insert(vw);
            }
        }
    }
    found
}

/// Evaluate all deterministic derived-link gates on a single `(mb, dc)` pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairGateVerdict {
    Accept,
    RejectOverrideDeny,
    RejectTrackCount,
    RejectVersionWord,
    RejectTrackTitles,
    RejectDurationConflict,
    RejectSingleTrackNoDuration,
}

pub fn evaluate_derived_pair(
    mb: &DerivedCandidate,
    dc: &DerivedCandidate,
    overrides: &LinkOverrides,
) -> PairGateVerdict {
    if overrides
        .deny
        .contains(&(mb.album_key.clone(), dc.album_key.clone()))
    {
        return PairGateVerdict::RejectOverrideDeny;
    }

    let tc = mb.track_titles.len();
    if tc == 0 || tc != dc.track_titles.len() {
        return PairGateVerdict::RejectTrackCount;
    }

    if extract_version_words(&mb.title) != extract_version_words(&dc.title) {
        return PairGateVerdict::RejectVersionWord;
    }

    let mut matched_titles = 0usize;
    for (mt, dt) in mb.track_titles.iter().zip(&dc.track_titles) {
        let nm = normalise_title(Some(mt));
        let nd = normalise_title(Some(dt));
        if !nm.is_empty() && nm == nd {
            matched_titles += 1;
        }
    }
    if matched_titles.saturating_mul(5) < tc.saturating_mul(4) {
        return PairGateVerdict::RejectTrackTitles;
    }

    let mut paired_durs = 0usize;
    for i in 0..tc {
        let md = mb
            .track_durs_ms
            .get(i)
            .copied()
            .flatten()
            .filter(|&v| v > 0);
        let dd = dc
            .track_durs_ms
            .get(i)
            .copied()
            .flatten()
            .filter(|&v| v > 0);
        if let (Some(m_ms), Some(d_ms)) = (md, dd) {
            if m_ms.abs_diff(d_ms) > MAX_TRACK_DUR_DIFF_MS {
                return PairGateVerdict::RejectDurationConflict;
            }
            paired_durs += 1;
        }
    }
    if tc == 1 && paired_durs == 0 {
        return PairGateVerdict::RejectSingleTrackNoDuration;
    }

    PairGateVerdict::Accept
}

/// Pure in-memory matcher implementing per-key 1:1, **global 1:1 across all keys**,
/// all content gates, and validated `deny`/`force` overrides using the exact same
/// shared resolution pass as production compilation.
pub fn match_derived_link_candidates(
    mb_items: &[DerivedCandidate],
    dc_items: &[DerivedCandidate],
    overrides: &LinkOverrides,
) -> Result<DerivedLinksMap, CompilerError> {
    let ctx = OverrideValidationContext {
        existing_mb_keys: mb_items.iter().map(|c| c.album_key.clone()).collect(),
        existing_dc_keys: dc_items.iter().map(|c| c.album_key.clone()).collect(),
        ..OverrideValidationContext::default()
    };
    match_derived_link_candidates_with_context(mb_items, dc_items, overrides, &ctx)
}

/// Pure in-memory matcher accepting an explicit [`OverrideValidationContext`]
/// (e.g. to test explicit crosswalk conflicts and nonexistent forced endpoints).
pub fn match_derived_link_candidates_with_context(
    mb_items: &[DerivedCandidate],
    dc_items: &[DerivedCandidate],
    overrides: &LinkOverrides,
    ctx: &OverrideValidationContext,
) -> Result<DerivedLinksMap, CompilerError> {
    let mut summary = DerivedLinksSummary {
        unlinked_mb_candidates: mb_items.len() as u64,
        ..DerivedLinksSummary::default()
    };
    for c in dc_items {
        if c.album_key.starts_with("dm:") {
            summary.unlinked_dc_master_candidates += 1;
        } else if c.album_key.starts_with("dr:") {
            summary.unlinked_dc_standalone_candidates += 1;
        }
    }

    let mut mb_by_key: HashMap<Vec<u8>, Vec<DerivedCandidate>> = HashMap::new();
    for c in mb_items {
        if let Some(k) = exact_derived_key(&c.artist, &c.title) {
            mb_by_key.entry(k).or_default().push(c.clone());
        }
    }
    let mut dc_by_key: HashMap<Vec<u8>, Vec<DerivedCandidate>> = HashMap::new();
    for c in dc_items {
        if let Some(k) = exact_derived_key(&c.artist, &c.title) {
            dc_by_key.entry(k).or_default().push(c.clone());
        }
    }

    let mut candidate_edges: Vec<(DerivedCandidate, DerivedCandidate)> = Vec::new();
    let mut global_mb_deg: HashMap<String, usize> = HashMap::new();
    let mut global_dc_deg: HashMap<String, usize> = HashMap::new();
    collect_per_key_edges(
        mb_by_key,
        &dc_by_key,
        &mut candidate_edges,
        &mut global_mb_deg,
        &mut global_dc_deg,
        &mut summary,
    );

    resolve_candidate_edges(
        candidate_edges,
        &global_mb_deg,
        &global_dc_deg,
        overrides,
        ctx,
        summary,
    )
}

fn collect_per_key_edges(
    mb_by_key: HashMap<Vec<u8>, Vec<DerivedCandidate>>,
    dc_by_key: &HashMap<Vec<u8>, Vec<DerivedCandidate>>,
    candidate_edges: &mut Vec<(DerivedCandidate, DerivedCandidate)>,
    global_mb_deg: &mut HashMap<String, usize>,
    global_dc_deg: &mut HashMap<String, usize>,
    summary: &mut DerivedLinksSummary,
) {
    for (key, mbs) in mb_by_key {
        let Some(dcs) = dc_by_key.get(&key) else {
            continue;
        };
        summary.shared_key_groups += 1;
        if mbs.len() == 1 && dcs.len() == 1 {
            if let Some(m) = mbs.into_iter().next() {
                let d = dcs[0].clone();
                summary.per_key_one_to_one_pairs += 1;
                *global_mb_deg.entry(m.album_key.clone()).or_insert(0) += 1;
                *global_dc_deg.entry(d.album_key.clone()).or_insert(0) += 1;
                candidate_edges.push((m, d));
            }
        } else {
            summary.rejected_ambiguous_key += (mbs.len().max(dcs.len())) as u64;
        }
    }
}

/// Shared acceptance and override-resolution pass used by both disk-backed
/// production compilation and in-memory unit tests.
fn resolve_candidate_edges(
    mut candidate_edges: Vec<(DerivedCandidate, DerivedCandidate)>,
    global_mb_deg: &HashMap<String, usize>,
    global_dc_deg: &HashMap<String, usize>,
    overrides: &LinkOverrides,
    ctx: &OverrideValidationContext,
    mut summary: DerivedLinksSummary,
) -> Result<DerivedLinksMap, CompilerError> {
    validate_overrides_conflicts(overrides)?;

    candidate_edges.sort_by(|a, b| {
        a.0.album_key
            .cmp(&b.0.album_key)
            .then_with(|| a.1.album_key.cmp(&b.1.album_key))
    });

    let mut out = DerivedLinksMap::default();
    for (m, d) in candidate_edges {
        let m_deg = global_mb_deg.get(&m.album_key).copied().unwrap_or(0);
        let d_deg = global_dc_deg.get(&d.album_key).copied().unwrap_or(0);
        if m_deg != 1 || d_deg != 1 {
            summary.rejected_global_non_unique += 1;
            continue;
        }
        match evaluate_derived_pair(&m, &d, overrides) {
            PairGateVerdict::Accept => {
                out.insert_accepted(m.album_key, d.album_key, TIER_EXACT_TITLE_TRACKS);
            }
            PairGateVerdict::RejectOverrideDeny => summary.rejected_override_deny += 1,
            PairGateVerdict::RejectTrackCount => summary.rejected_track_count += 1,
            PairGateVerdict::RejectVersionWord => summary.rejected_version_word += 1,
            PairGateVerdict::RejectTrackTitles => summary.rejected_track_titles += 1,
            PairGateVerdict::RejectDurationConflict => summary.rejected_duration_conflict += 1,
            PairGateVerdict::RejectSingleTrackNoDuration => {
                summary.rejected_single_track_no_duration += 1
            }
        }
    }

    apply_force_overrides(&mut out, overrides, ctx)?;

    // Recompute acceptance counters strictly from the final resolved map so
    // forcing a link over an automatic link never double-counts or inflates
    // automatic counters.
    summary.accepted_auto_dm = 0;
    summary.accepted_auto_dr = 0;
    summary.accepted_override_force = 0;
    for link in out.mb_to_link.values() {
        if link.tier == TIER_OVERRIDE_FORCE {
            summary.accepted_override_force += 1;
        } else if link.dc_id.starts_with("dm:") {
            summary.accepted_auto_dm += 1;
        } else if link.dc_id.starts_with("dr:") {
            summary.accepted_auto_dr += 1;
        }
    }
    summary.total_accepted = out.mb_to_link.len() as u64;
    out.summary = summary;
    Ok(out)
}

fn apply_force_overrides(
    map: &mut DerivedLinksMap,
    overrides: &LinkOverrides,
    ctx: &OverrideValidationContext,
) -> Result<(), CompilerError> {
    if overrides.force.is_empty() {
        return Ok(());
    }

    for (mb_key, dc_key) in &overrides.force {
        if !ctx.existing_mb_keys.contains(mb_key) {
            return Err(CompilerError::InvalidArgs(format!(
                "link-overrides force MB endpoint '{mb_key}' does not exist in source population"
            )));
        }
        if !ctx.existing_dc_keys.contains(dc_key) {
            return Err(CompilerError::InvalidArgs(format!(
                "link-overrides force Discogs endpoint '{dc_key}' does not exist in source \
                 population"
            )));
        }
        if ctx.crosswalk_linked_mb_keys.contains(mb_key) {
            return Err(CompilerError::InvalidArgs(format!(
                "link-overrides force MB endpoint '{mb_key}' conflicts with an existing explicit \
                 MB<->Discogs crosswalk link"
            )));
        }
        if ctx.crosswalk_linked_dc_keys.contains(dc_key) {
            return Err(CompilerError::InvalidArgs(format!(
                "link-overrides force Discogs endpoint '{dc_key}' conflicts with an existing \
                 explicit MB<->Discogs crosswalk link"
            )));
        }
    }

    for (mb_key, dc_key) in &overrides.force {
        // Remove any conflicting auto-derived link on either endpoint.
        if let Some(prev) = map.mb_to_link.remove(mb_key) {
            remove_dc_reverse_index(map, &prev.dc_id);
        }
        if let Some(prev_mb) = find_mb_for_dc(map, dc_key) {
            map.mb_to_link.remove(&prev_mb);
            remove_dc_reverse_index(map, dc_key);
        }
        map.insert_accepted(mb_key.clone(), dc_key.clone(), TIER_OVERRIDE_FORCE);
    }
    Ok(())
}

fn find_mb_for_dc(map: &DerivedLinksMap, dc_key: &str) -> Option<String> {
    if let Some(rest) = dc_key.strip_prefix("dm:")
        && let Ok(mid) = rest.parse::<u32>()
    {
        return map.dc_master_to_mb_key.get(&mid).cloned();
    }
    if let Some(rest) = dc_key.strip_prefix("dr:")
        && let Ok(rid) = rest.parse::<u32>()
    {
        return map.dc_rel_to_mb_key.get(&rid).cloned();
    }
    None
}

fn remove_dc_reverse_index(map: &mut DerivedLinksMap, dc_key: &str) {
    if let Some(rest) = dc_key.strip_prefix("dm:")
        && let Ok(mid) = rest.parse::<u32>()
    {
        map.dc_master_to_mb_key.remove(&mid);
    } else if let Some(rest) = dc_key.strip_prefix("dr:")
        && let Ok(rid) = rest.parse::<u32>()
    {
        map.dc_rel_to_mb_key.remove(&rid);
    }
}

/// Run the full-planet 16-bucket disk-backed derived MB <-> Discogs linker
/// pre-pass over PostgreSQL mirror tables, then the link steps but those left out.
pub fn compute_derived_links(
    pg: &PgClient,
    lookups: &SharedLookups,
    overrides: &LinkOverrides,
    left_out: &str,
    work_dir: &Path,
) -> Result<DerivedLinksMap, CompilerError> {
    validate_overrides_conflicts(overrides)?;
    let wanted_force_mb: HashSet<&str> = overrides.force.iter().map(|(m, _)| m.as_str()).collect();
    let wanted_force_dc: HashSet<&str> = overrides.force.iter().map(|(_, d)| d.as_str()).collect();
    let mut override_ctx = OverrideValidationContext::default();

    let dl_dir = work_dir.join("derived_links");
    if dl_dir.exists() {
        fs::remove_dir_all(&dl_dir)
            .map_err(|e| CompilerError::io(dl_dir.display().to_string(), e))?;
    }
    fs::create_dir_all(&dl_dir).map_err(|e| CompilerError::io(dl_dir.display().to_string(), e))?;

    // Identify MB RGs that already have a crosswalk standalone Discogs release link,
    // and check existence / crosswalk conflicts for any forced `dr:` override endpoints.
    let linked = lookups.lone_rel_rg_ids.values().flatten();
    let rgs_with_crosswalk_lone_rel: HashSet<i32> = linked.copied().collect();
    if !wanted_force_dc.is_empty() {
        pg.stream_copy(
            "derived_links.lone_crosswalk",
            "SELECT id FROM discogs.release WHERE master_id IS NULL",
            |row| {
                let rid = row.req_u32(0, "dl_lone")?;
                let dr_key = format!("dr:{rid}");
                if wanted_force_dc.contains(dr_key.as_str()) {
                    override_ctx.existing_dc_keys.insert(dr_key.clone());
                    if lookups.dc_rel_to_mb_rel_id.contains_key(&rid) {
                        override_ctx.crosswalk_linked_dc_keys.insert(dr_key);
                    }
                }
                Ok(())
            },
        )?;
    }

    let mut mb_writers = create_bucket_writers(&dl_dir, "mb")?;
    let mut dc_writers = create_bucket_writers(&dl_dir, "dc")?;
    let mut summary = DerivedLinksSummary::default();
    let mut steps = LinkSteps::new()?;

    // 1. Stream unlinked MB RGs (no crosswalk master AND no crosswalk standalone release)
    //    directly into the 16 buckets, then stream canonical-release tracks straight into
    //    their matching bucket (keeping peak RAM < 400 MiB at full planet scale).
    let mut enc_buf = Vec::with_capacity(512);
    let mut mb_rep_rel_route: HashMap<i32, (usize, String)> = HashMap::new();
    pg.stream_copy(
        "derived_links.mb_unlinked_rgs",
        "WITH rep AS ( \
           SELECT DISTINCT ON (r.release_group) r.release_group AS rg_id, r.id AS rel_id \
           FROM mb.release r \
           ORDER BY r.release_group, r.status NULLS LAST, r.id \
         ) \
         SELECT rg.id, rg.gid::text, ac.name, rg.name, COALESCE(rep.rel_id, 0), \
                rg.artist_credit, rg.type \
         FROM mb.release_group rg \
         JOIN mb.artist_credit ac ON ac.id = rg.artist_credit \
         LEFT JOIN rep ON rep.rg_id = rg.id",
        |row| {
            let rg_id = row.req_i32(0, "dl_mb_rg")?;
            let rg_gid = row.req_str(1, "dl_mb_rg")?.to_ascii_lowercase();
            let album_key = format!("m:{rg_gid}");
            let is_xwalk = lookups.mb_rg_id_to_dc_master.contains_key(&rg_id)
                || rgs_with_crosswalk_lone_rel.contains(&rg_id);
            if !wanted_force_mb.is_empty() && wanted_force_mb.contains(album_key.as_str()) {
                override_ctx.existing_mb_keys.insert(album_key.clone());
                if is_xwalk {
                    override_ctx
                        .crosswalk_linked_mb_keys
                        .insert(album_key.clone());
                }
            }
            if is_xwalk {
                return Ok(());
            }
            let artist = row.str_or_empty(2);
            let title = row.str_or_empty(3);
            let (credit, kind) = (row.opt_i32(5).unwrap_or(0), row.opt_i32(6).unwrap_or(0));
            steps.mb_album(rg_id, credit, kind, artist, title);
            let rep_rel_id = row.opt_i32(4).unwrap_or(0);
            let Some(key) = exact_derived_key(artist, title) else {
                return Ok(());
            };
            if rep_rel_id <= 0 {
                return Ok(());
            }
            let b = derived_bucket(&key);
            summary.unlinked_mb_candidates += 1;
            write_bucket_hdr(
                &mut mb_writers[b],
                &dl_dir,
                "mb",
                b,
                &key,
                &album_key,
                artist,
                title,
                &mut enc_buf,
            )?;
            mb_rep_rel_route.insert(rep_rel_id, (b, album_key));
            Ok(())
        },
    )?;

    steps.read_musicbrainz(pg)?;
    pg.stream_copy(
        "derived_links.mb_rep_tracks",
        "SELECT m.release, m.position, t.position, t.name, COALESCE(t.length, -1), \
                t.is_data_track \
         FROM mb.track t \
         JOIN mb.medium m ON m.id = t.medium",
        |row| {
            let rel_id = row.req_i32(0, "dl_mb_tr")?;
            let d = row.opt_u32(1).unwrap_or(1);
            let p = row.opt_u32(2).unwrap_or(1);
            let name = row.str_or_empty(3);
            let len_ms = row.opt_i32(4).filter(|&v| v > 0).map_or(0, |v| v as u32);
            if row.opt_bool(5) != Some(true) {
                steps.mb_track(rel_id, d, p, name, len_ms);
            }
            let Some((b, album_key)) = mb_rep_rel_route.get(&rel_id) else {
                return Ok(());
            };
            write_bucket_track(
                &mut mb_writers[*b],
                &dl_dir,
                "mb",
                *b,
                album_key,
                d,
                p,
                name,
                len_ms,
                &mut enc_buf,
            )
        },
    )?;
    drop(mb_rep_rel_route);
    steps.end_mb_tracks();
    flush_bucket_writers(mb_writers, &dl_dir, "mb")?;

    // 2. Stream unlinked Discogs masters (`dm:`) + eligible unlinked standalones (`dr:`)
    //    and their tracks straight into the 16 buckets.
    //    The bucket and the main release of each master.
    let mut dc_mains: HashMap<u32, (usize, u32)> = HashMap::new();
    pg.stream_copy(
        "derived_links.dc_unlinked_masters",
        "SELECT m.id, COALESCE(m.main_release_id, 0), \
                COALESCE(m.artist_names::text, '{}'), COALESCE(m.title, ''), \
                COALESCE(m.artist_ids::text, '{}') \
         FROM discogs.master m",
        |row| {
            let mid = row.req_u32(0, "dl_dcm")?;
            let album_key = format!("dm:{mid}");
            let is_xwalk = lookups.dc_master_to_rg_gid.contains_key(&mid)
                || lookups.dc_master_to_rg_gids.contains_key(&mid);
            if !wanted_force_dc.is_empty() && wanted_force_dc.contains(album_key.as_str()) {
                override_ctx.existing_dc_keys.insert(album_key.clone());
                if is_xwalk {
                    override_ctx
                        .crosswalk_linked_dc_keys
                        .insert(album_key.clone());
                }
            }
            let credit = DcCredit {
                title: row.str_or_empty(3),
                ids: row.str_or_empty(4),
                names: row.str_or_empty(2),
            };
            steps.dc_master(mid, credit);
            if is_xwalk {
                return Ok(());
            }
            let main_rid = row.opt_u32(1).unwrap_or(0);
            if main_rid == 0 {
                return Ok(());
            }
            let artist = join_dc_artist_names(row.str_or_empty(2));
            let title = row.str_or_empty(3);
            let Some(key) = exact_derived_key(&artist, title) else {
                return Ok(());
            };
            let b = derived_bucket(&key);
            summary.unlinked_dc_master_candidates += 1;
            write_bucket_hdr(
                &mut dc_writers[b],
                &dl_dir,
                "dc",
                b,
                &key,
                &album_key,
                &artist,
                title,
                &mut enc_buf,
            )?;
            dc_mains.insert(mid, (b, main_rid));
            Ok(())
        },
    )?;

    let mut dc_rel_route: HashMap<u32, (usize, String)> = HashMap::new();
    pg.stream_copy(
        "derived_links.dc_releases",
        "SELECT r.id, COALESCE(r.master_id, 0), COALESCE(r.title, ''), \
                COALESCE(r.artist_ids::text, '{}'), COALESCE(r.artist_names::text, '{}'), \
                COALESCE(r.year, 0), COALESCE(r.track_count, 0) \
         FROM discogs.release r",
        |row| {
            let rid = row.req_u32(0, "dl_dcr")?;
            let mid = row.req_u32(1, "dl_dcr")?;
            let credit = DcCredit {
                title: row.str_or_empty(2),
                ids: row.str_or_empty(3),
                names: row.str_or_empty(4),
            };
            steps.dc_release(rid, mid, row.opt_i32(5).unwrap_or(0), credit);
            if mid > 0 {
                // Another master may name this release, too, but it is not that one's.
                if let Some(&(b, _)) = dc_mains.get(&mid).filter(|main| main.1 == rid) {
                    dc_rel_route.insert(rid, (b, format!("dm:{mid}")));
                }
                return Ok(());
            }
            if lookups.dc_rel_to_mb_rel_id.contains_key(&rid) {
                return Ok(());
            }
            let tc = row.opt_u32(6).unwrap_or(0);
            if !lookups.is_eligible_standalone(rid, tc) {
                return Ok(());
            }
            let artist = join_dc_artist_names(credit.names);
            let title = credit.title;
            let Some(key) = exact_derived_key(&artist, title) else {
                return Ok(());
            };
            let b = derived_bucket(&key);
            let album_key = format!("dr:{rid}");
            summary.unlinked_dc_standalone_candidates += 1;
            write_bucket_hdr(
                &mut dc_writers[b],
                &dl_dir,
                "dc",
                b,
                &key,
                &album_key,
                &artist,
                title,
                &mut enc_buf,
            )?;
            dc_rel_route.insert(rid, (b, album_key));
            Ok(())
        },
    )?;

    steps.end_dc_releases();
    pg.stream_copy(
        "derived_links.dc_tracks",
        "SELECT release_id, seq, COALESCE(position, ''), COALESCE(title, ''), \
                COALESCE(duration_s, -1) \
         FROM discogs.release_track \
         ORDER BY release_id, seq",
        |row| {
            let rid = row.req_u32(0, "dl_dc_tr")?;
            let pos = row.str_or_empty(2).trim();
            let secs = row.opt_i32(4).filter(|&s| s > 0).map_or(0, |s| s as u32);
            steps.dc_track(rid, row.str_or_empty(3), secs, !pos.is_empty());
            let Some((b, album_key)) = dc_rel_route.get(&rid) else {
                return Ok(());
            };
            if pos.is_empty() {
                return Ok(());
            }
            let seq = row.opt_u32(1).unwrap_or(0);
            let title = row.str_or_empty(3);
            let dur_ms = row
                .opt_i32(4)
                .filter(|&s| s > 0)
                .and_then(|s| (s as u32).checked_mul(1_000))
                .unwrap_or(0);
            write_bucket_track(
                &mut dc_writers[*b],
                &dl_dir,
                "dc",
                *b,
                album_key,
                1,
                seq,
                title,
                dur_ms,
                &mut enc_buf,
            )
        },
    )?;
    drop(dc_rel_route);
    flush_bucket_writers(dc_writers, &dl_dir, "dc")?;

    // 3. Process the 16 buckets sequentially using the shared edge collector and
    //    shared resolution pass (global 1:1 + gates + validated overrides).
    let mut candidate_edges: Vec<(DerivedCandidate, DerivedCandidate)> = Vec::new();
    let mut global_mb_deg: HashMap<String, usize> = HashMap::new();
    let mut global_dc_deg: HashMap<String, usize> = HashMap::new();

    for b in 0..N_DERIVED_BUCKETS {
        let mb_path = dl_dir.join(format!("mb_b{b:02}.bin"));
        let dc_path = dl_dir.join(format!("dc_b{b:02}.bin"));
        let mb_map = read_bucket_candidates(&mb_path)?;
        let dc_map = read_bucket_candidates(&dc_path)?;
        let _ = fs::remove_file(&mb_path);
        let _ = fs::remove_file(&dc_path);

        collect_per_key_edges(
            mb_map,
            &dc_map,
            &mut candidate_edges,
            &mut global_mb_deg,
            &mut global_dc_deg,
            &mut summary,
        );
    }
    let _ = fs::remove_dir_all(&dl_dir);
    let before = candidate_edges.len();
    let refused = lookups.verdicts.with(Verdict::Refused);
    let refused: HashSet<(&str, &str)> = refused.map(|(_, r)| r.card.place()).collect();
    candidate_edges.retain(|(m, d)| {
        let rg_gid = m.album_key.trim_start_matches("m:");
        !refused.contains(&(rg_gid, &*d.album_key))
    });
    summary.rejected_by_reader = (before - candidate_edges.len()) as u64;

    let mut derived = resolve_candidate_edges(
        candidate_edges,
        &global_mb_deg,
        &global_dc_deg,
        overrides,
        &override_ctx,
        summary,
    )?;
    steps.link(pg, lookups, overrides, left_out, &mut derived)?;
    Ok(derived)
}

fn join_dc_artist_names(pg_arr: &str) -> String {
    parse_pg_text_array(pg_arr)
        .iter()
        .map(|s| strip_discogs_disambig(s))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn create_bucket_writers(dir: &Path, prefix: &str) -> Result<Vec<BufWriter<File>>, CompilerError> {
    let mut writers = Vec::with_capacity(N_DERIVED_BUCKETS);
    for b in 0..N_DERIVED_BUCKETS {
        let p = dir.join(format!("{prefix}_b{b:02}.bin"));
        let f = File::create(&p).map_err(|e| CompilerError::io(p.display().to_string(), e))?;
        writers.push(BufWriter::with_capacity(256 * 1024, f));
    }
    Ok(writers)
}

fn flush_bucket_writers(
    mut writers: Vec<BufWriter<File>>,
    dir: &Path,
    prefix: &str,
) -> Result<(), CompilerError> {
    for (b, w) in writers.iter_mut().enumerate() {
        let p = dir.join(format!("{prefix}_b{b:02}.bin"));
        w.flush()
            .map_err(|e| CompilerError::io(p.display().to_string(), e))?;
    }
    Ok(())
}

const DL_REC_HDR: u8 = 1;
const DL_REC_TRACK: u8 = 2;

fn derived_bucket(key: &[u8]) -> usize {
    (blake3::hash(key).as_bytes()[0] & 0x0F) as usize
}

#[allow(clippy::too_many_arguments)]
fn write_bucket_hdr(
    w: &mut BufWriter<File>,
    dir: &Path,
    prefix: &str,
    bucket: usize,
    key: &[u8],
    album_key: &str,
    artist: &str,
    title: &str,
    buf: &mut Vec<u8>,
) -> Result<(), CompilerError> {
    buf.clear();
    put_u32(buf, key.len() as u32);
    buf.extend_from_slice(key);
    put_str(buf, album_key);
    put_str(buf, artist);
    put_str(buf, title);
    write_tagged_rec(w, dir, prefix, bucket, DL_REC_HDR, buf)
}

#[allow(clippy::too_many_arguments)]
fn write_bucket_track(
    w: &mut BufWriter<File>,
    dir: &Path,
    prefix: &str,
    bucket: usize,
    album_key: &str,
    disc: u32,
    pos: u32,
    title: &str,
    dur_ms: u32,
    buf: &mut Vec<u8>,
) -> Result<(), CompilerError> {
    buf.clear();
    put_str(buf, album_key);
    put_u32(buf, disc);
    put_u32(buf, pos);
    put_str(buf, title);
    put_u32(buf, dur_ms);
    write_tagged_rec(w, dir, prefix, bucket, DL_REC_TRACK, buf)
}

fn write_tagged_rec(
    w: &mut BufWriter<File>,
    dir: &Path,
    prefix: &str,
    bucket: usize,
    tag: u8,
    payload: &[u8],
) -> Result<(), CompilerError> {
    let plen = u32::try_from(payload.len())
        .map_err(|_| CompilerError::InvalidArgs("derived payload overflows u32".into()))?;
    let err_path = || {
        dir.join(format!("{prefix}_b{bucket:02}.bin"))
            .display()
            .to_string()
    };
    w.write_all(&[tag])
        .map_err(|e| CompilerError::io(err_path(), e))?;
    w.write_all(&plen.to_le_bytes())
        .map_err(|e| CompilerError::io(err_path(), e))?;
    w.write_all(payload)
        .map_err(|e| CompilerError::io(err_path(), e))?;
    Ok(())
}

fn read_bucket_candidates(
    path: &Path,
) -> Result<HashMap<Vec<u8>, Vec<DerivedCandidate>>, CompilerError> {
    let path_str = path.display().to_string();
    let file = File::open(path).map_err(|e| CompilerError::io(&path_str, e))?;
    let mut reader = BufReader::with_capacity(1 << 20, file);

    struct PendingCand {
        key: Vec<u8>,
        artist: String,
        title: String,
        tracks: Vec<(u32, u32, String, Option<u32>)>,
    }

    let mut by_album: HashMap<String, PendingCand> = HashMap::new();
    let mut hdr_buf = [0u8; 5];
    let mut payload = Vec::with_capacity(256);

    loop {
        if !read_exact_or_clean_eof(&mut reader, &mut hdr_buf)
            .map_err(|e| CompilerError::io(&path_str, e))?
        {
            break;
        }
        let tag = hdr_buf[0];
        let plen = u32::from_le_bytes([hdr_buf[1], hdr_buf[2], hdr_buf[3], hdr_buf[4]]) as usize;
        payload.resize(plen, 0);
        reader
            .read_exact(&mut payload)
            .map_err(|e| CompilerError::io(&path_str, e))?;

        let mut cur = payload.as_slice();
        match tag {
            DL_REC_HDR => {
                let Some(klen) = get_u32(&mut cur).map(|v| v as usize) else {
                    continue;
                };
                if cur.len() < klen {
                    continue;
                }
                let key = cur[..klen].to_vec();
                cur = &cur[klen..];
                let (Some(album_key), Some(artist), Some(title)) =
                    (get_str(&mut cur), get_str(&mut cur), get_str(&mut cur))
                else {
                    continue;
                };
                by_album.insert(
                    album_key.to_owned(),
                    PendingCand {
                        key,
                        artist: artist.to_owned(),
                        title: title.to_owned(),
                        tracks: Vec::new(),
                    },
                );
            }
            DL_REC_TRACK => {
                let (Some(album_key), Some(disc), Some(pos), Some(title), Some(dur_raw)) = (
                    get_str(&mut cur),
                    get_u32(&mut cur),
                    get_u32(&mut cur),
                    get_str(&mut cur),
                    get_u32(&mut cur),
                ) else {
                    continue;
                };
                if let Some(entry) = by_album.get_mut(album_key) {
                    entry.tracks.push((
                        disc,
                        pos,
                        title.to_owned(),
                        (dur_raw > 0).then_some(dur_raw),
                    ));
                }
            }
            _ => {}
        }
    }

    let mut by_key: HashMap<Vec<u8>, Vec<DerivedCandidate>> = HashMap::new();
    for (album_key, mut p) in by_album {
        if p.tracks.is_empty() {
            continue;
        }
        p.tracks
            .sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let track_titles = p.tracks.iter().map(|t| t.2.clone()).collect();
        let track_durs_ms = p.tracks.iter().map(|t| t.3).collect();
        by_key.entry(p.key).or_default().push(DerivedCandidate {
            album_key,
            artist: p.artist,
            title: p.title,
            track_titles,
            track_durs_ms,
        });
    }
    Ok(by_key)
}

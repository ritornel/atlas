//! Full-planet credit-part sizing and architectural comparison telemetry
//! written to `v1/{gen}/atlas_credits_telemetry.json`.
//!
//! Records exact raw & `zstd -19` wire byte breakdowns across all five album
//! strata (`linked_mb`, `derived_linked_mb`, `unlinked_mb`, `unlinked_dm`,
//! `standalone_dr`), explicitly isolating:
//! - parts without role detail (`emit_detail = false`) and with it (`emit_detail = true`),
//!   including the standalone `dr:` role-detail byte delta,
//! - separate `p` tables vs. a shared `p` table across `mb_p` + `dc_p` (1-in-16 sample),
//! - parts per edition vs. 2-cluster + studio fallback (1-in-32 sample of
//!   multi-edition masters),
//! - multi-RG master duplication bytes vs. a separate master-keyed namespace,
//! - overflow counts (`> 48,000 B` raw), max raw bytes, max overflow pages,
//! - `people.dc` studio-only vs. `+M/+a` counts,
//! - derived-link gate/gain telemetry, M:N crosswalk telemetry, and `dur_ds` `tc == 3`.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use atlas_credits::roles::RoleClass;
use atlas_credits::{DiscogsPart, DiscogsSheet, MbPart, PersonEntry};
use atlas_format::caps::{MAX_OVERFLOW_PAGE_RAW_BYTES, OVERFLOW_RECORD_THRESHOLD_BYTES};
use atlas_format::records::AlbumRecord;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::builders::derived_links::DerivedLinksSummary;
use crate::census::DurDsTelemetry;
use crate::error::CompilerError;
use crate::lookups::CrosswalkMnTelemetry;

/// Five strata tracked in `atlas_credits_telemetry.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AlbumStratum {
    LinkedMb,
    DerivedLinkedMb,
    UnlinkedMb,
    UnlinkedDm,
    StandaloneDr,
}

impl AlbumStratum {
    pub const ALL: [Self; 5] = [
        Self::LinkedMb,
        Self::DerivedLinkedMb,
        Self::UnlinkedMb,
        Self::UnlinkedDm,
        Self::StandaloneDr,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::LinkedMb => "linked_mb",
            Self::DerivedLinkedMb => "derived_linked_mb",
            Self::UnlinkedMb => "unlinked_mb",
            Self::UnlinkedDm => "unlinked_dm",
            Self::StandaloneDr => "standalone_dr",
        }
    }
}

/// Exact full-pass + 1-in-16 `zstd -19` sizing metrics for one album stratum.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StratumSizing {
    pub album_count: u64,
    pub albums_with_mb_p: u64,
    pub albums_with_dc_p: u64,
    pub albums_with_both_parts: u64,
    pub mb_p_raw_bytes_detail: u64,
    pub dc_p_raw_bytes_detail: u64,
    pub record_raw_bytes_detail: u64,
    pub overflow_gt_48kb_count: u64,
    pub max_mb_p_raw_bytes: usize,
    pub max_dc_p_raw_bytes: usize,
    pub max_record_raw_bytes: usize,
    pub max_overflow_pages: usize,
    // Exact 1-in-16 shard sample (`sid % 16 == 0`): parts rebuilt without role detail, and
    // with it.
    pub sample_1_in_16_albums: u64,
    pub sample_1_in_16_raw_base: u64,
    pub sample_1_in_16_raw_detail: u64,
    pub sample_1_in_16_zstd19_base: u64,
    pub sample_1_in_16_zstd19_detail: u64,
    pub projected_raw_base_bytes: u64,
    pub projected_raw_detail_bytes: u64,
    pub projected_role_detail_raw_delta: i64,
    pub projected_zstd19_base_bytes: u64,
    pub projected_zstd19_detail_bytes: u64,
    pub projected_role_detail_zstd19_delta: i64,
}

impl StratumSizing {
    pub fn finalize_projections(&mut self) {
        self.projected_raw_base_bytes = self.sample_1_in_16_raw_base.saturating_mul(16);
        self.projected_raw_detail_bytes = self.sample_1_in_16_raw_detail.saturating_mul(16);
        self.projected_role_detail_raw_delta =
            self.projected_raw_detail_bytes as i64 - self.projected_raw_base_bytes as i64;
        self.projected_zstd19_base_bytes = self.sample_1_in_16_zstd19_base.saturating_mul(16);
        self.projected_zstd19_detail_bytes = self.sample_1_in_16_zstd19_detail.saturating_mul(16);
        self.projected_role_detail_zstd19_delta =
            self.projected_zstd19_detail_bytes as i64 - self.projected_zstd19_base_bytes as i64;
    }
}

/// Separate `p` tables vs. shared `p` table comparison across `mb_p` + `dc_p`
/// measured on the 1-in-16 shard sample (`sid % 16 == 0`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedPeopleTableComparison {
    pub sample_1_in_16_both_parts_albums: u64,
    pub sample_1_in_16_separate_p_raw: u64,
    pub sample_1_in_16_shared_p_raw: u64,
    pub sample_1_in_16_separate_p_zstd19: u64,
    pub sample_1_in_16_shared_p_zstd19: u64,
    pub projected_raw_savings_bytes: i64,
    pub projected_zstd19_savings_bytes: i64,
}

impl SharedPeopleTableComparison {
    pub fn finalize_projections(&mut self) {
        self.projected_raw_savings_bytes = (self.sample_1_in_16_separate_p_raw as i64
            - self.sample_1_in_16_shared_p_raw as i64)
            .saturating_mul(16);
        self.projected_zstd19_savings_bytes = (self.sample_1_in_16_separate_p_zstd19 as i64
            - self.sample_1_in_16_shared_p_zstd19 as i64)
            .saturating_mul(16);
    }
}

/// Per-edition `DiscogsPart` vs. 2-cluster + studio fallback
/// measured on a 1-in-32 shard sample (`sid % 32 == 0`) of multi-edition masters.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TwoClusterComparison {
    pub sample_1_in_32_multi_edition_masters: u64,
    pub sample_1_in_32_per_edition_raw: u64,
    pub sample_1_in_32_two_cluster_raw: u64,
    pub sample_1_in_32_per_edition_zstd19: u64,
    pub sample_1_in_32_two_cluster_zstd19: u64,
    pub projected_per_edition_raw_bytes: u64,
    pub projected_two_cluster_raw_bytes: u64,
    pub projected_per_edition_zstd19_bytes: u64,
    pub projected_two_cluster_zstd19_bytes: u64,
}

impl TwoClusterComparison {
    pub fn finalize_projections(&mut self) {
        self.projected_per_edition_raw_bytes =
            self.sample_1_in_32_per_edition_raw.saturating_mul(32);
        self.projected_two_cluster_raw_bytes =
            self.sample_1_in_32_two_cluster_raw.saturating_mul(32);
        self.projected_per_edition_zstd19_bytes =
            self.sample_1_in_32_per_edition_zstd19.saturating_mul(32);
        self.projected_two_cluster_zstd19_bytes =
            self.sample_1_in_32_two_cluster_zstd19.saturating_mul(32);
    }
}

/// Exact cost of embedding multi-RG Discogs masters' `dc_p` in each linked RG
/// vs. storing a separate master-keyed namespace.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiRgDuplicationTelemetry {
    pub multi_rg_extra_embeddings: u64,
    pub duplicated_dc_p_raw_bytes: u64,
    pub sample_1_in_16_duplicated_dc_p_zstd19: u64,
    pub projected_duplicated_dc_p_zstd19_bytes: u64,
}

impl MultiRgDuplicationTelemetry {
    pub fn finalize_projections(&mut self) {
        self.projected_duplicated_dc_p_zstd19_bytes = self
            .sample_1_in_16_duplicated_dc_p_zstd19
            .saturating_mul(16);
    }
}

/// Counts of `people.dc` entries under the rule of `derive_people_dc`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeopleDcRuleTelemetry {
    pub entries_studio_only: u64,
    pub entries_with_mastering_and_artwork: u64,
    pub albums_emitting_studio_only: u64,
    pub albums_emitting_with_mastering_and_artwork: u64,
}

/// Top-level telemetry report written to `v1/{gen}/atlas_credits_telemetry.json`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AtlasCreditsTelemetry {
    pub generation_id: String,
    pub strata: BTreeMap<String, StratumSizing>,
    pub standalone_dr_role_detail_raw_delta: i64,
    pub standalone_dr_role_detail_zstd19_delta: i64,
    pub shared_people_table: SharedPeopleTableComparison,
    pub two_cluster_vs_per_edition: TwoClusterComparison,
    pub multi_rg_duplication: MultiRgDuplicationTelemetry,
    pub people_dc_rule: PeopleDcRuleTelemetry,
    pub derived_links: DerivedLinksSummary,
    pub crosswalk_mn: CrosswalkMnTelemetry,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dur_ds: Option<DurDsTelemetry>,
}

impl AtlasCreditsTelemetry {
    pub fn new(generation_id: &str) -> Self {
        let mut strata = BTreeMap::new();
        for s in AlbumStratum::ALL {
            strata.insert(s.name().to_owned(), StratumSizing::default());
        }
        Self {
            generation_id: generation_id.to_owned(),
            strata,
            ..Self::default()
        }
    }

    /// Observe one finalized album record for full-pass raw/overflow stats.
    pub fn observe_album(
        &mut self,
        stratum: AlbumStratum,
        rec: &AlbumRecord,
        rec_raw_len: usize,
        is_extra_multi_rg_copy: bool,
    ) -> Result<(usize, usize), CompilerError> {
        let mb_raw = match rec.mb_p.as_ref() {
            Some(p) => p
                .to_compact_json()
                .map_err(|e| CompilerError::Json(e.to_string()))?
                .len(),
            None => 0,
        };
        let dc_raw = match rec.dc_p.as_ref() {
            Some(p) => p
                .to_compact_json()
                .map_err(|e| CompilerError::Json(e.to_string()))?
                .len(),
            None => 0,
        };

        let entry = self.strata.entry(stratum.name().to_owned()).or_default();
        entry.album_count += 1;
        if rec.mb_p.is_some() {
            entry.albums_with_mb_p += 1;
        }
        if rec.dc_p.is_some() {
            entry.albums_with_dc_p += 1;
        }
        if rec.mb_p.is_some() && rec.dc_p.is_some() {
            entry.albums_with_both_parts += 1;
        }
        entry.mb_p_raw_bytes_detail += mb_raw as u64;
        entry.dc_p_raw_bytes_detail += dc_raw as u64;
        entry.record_raw_bytes_detail += rec_raw_len as u64;
        entry.max_mb_p_raw_bytes = entry.max_mb_p_raw_bytes.max(mb_raw);
        entry.max_dc_p_raw_bytes = entry.max_dc_p_raw_bytes.max(dc_raw);
        entry.max_record_raw_bytes = entry.max_record_raw_bytes.max(rec_raw_len);
        if rec_raw_len > OVERFLOW_RECORD_THRESHOLD_BYTES {
            entry.overflow_gt_48kb_count += 1;
            let pages = rec_raw_len.div_ceil(MAX_OVERFLOW_PAGE_RAW_BYTES);
            entry.max_overflow_pages = entry.max_overflow_pages.max(pages);
        }

        if is_extra_multi_rg_copy && dc_raw > 0 {
            self.multi_rg_duplication.multi_rg_extra_embeddings += 1;
            self.multi_rg_duplication.duplicated_dc_p_raw_bytes += dc_raw as u64;
        }

        Ok((mb_raw, dc_raw))
    }

    pub fn finalize_all(&mut self) {
        for s in self.strata.values_mut() {
            s.finalize_projections();
        }
        if let Some(dr) = self.strata.get(AlbumStratum::StandaloneDr.name()) {
            self.standalone_dr_role_detail_raw_delta = dr.projected_role_detail_raw_delta;
            self.standalone_dr_role_detail_zstd19_delta = dr.projected_role_detail_zstd19_delta;
        }
        self.shared_people_table.finalize_projections();
        self.two_cluster_vs_per_edition.finalize_projections();
        self.multi_rg_duplication.finalize_projections();
    }
}

/// Per-shard sample accumulator for realistic `zstd -19` measurements across
/// sampled shards (`sid % 16 == 0` and `sid % 32 == 0`).
#[derive(Debug, Default)]
pub struct ShardSampleBuffers {
    pub detail_by_stratum: HashMap<AlbumStratum, Vec<u8>>,
    pub base_by_stratum: HashMap<AlbumStratum, Vec<u8>>,
    pub albums_by_stratum: HashMap<AlbumStratum, u64>,
    pub separate_p_buf: Vec<u8>,
    pub shared_p_buf: Vec<u8>,
    pub both_parts_count: u64,
    pub per_edition_buf: Vec<u8>,
    pub two_cluster_buf: Vec<u8>,
    pub multi_edition_count: u64,
    pub dup_dc_p_buf: Vec<u8>,
}

impl ShardSampleBuffers {
    /// Compress all sampled shard buffers at `zstd -19` and fold into `telemetry`.
    pub fn flush_into(self, telemetry: &mut AtlasCreditsTelemetry) -> Result<(), CompilerError> {
        for stratum in AlbumStratum::ALL {
            let cnt = self.albums_by_stratum.get(&stratum).copied().unwrap_or(0);
            if cnt == 0 {
                continue;
            }
            let detail_raw = self
                .detail_by_stratum
                .get(&stratum)
                .map_or(&[][..], Vec::as_slice);
            let base_raw = self
                .base_by_stratum
                .get(&stratum)
                .map_or(&[][..], Vec::as_slice);
            let detail_z = zstd19_len(detail_raw)?;
            let base_z = zstd19_len(base_raw)?;
            let entry = telemetry
                .strata
                .entry(stratum.name().to_owned())
                .or_default();
            entry.sample_1_in_16_albums += cnt;
            entry.sample_1_in_16_raw_detail += detail_raw.len() as u64;
            entry.sample_1_in_16_raw_base += base_raw.len() as u64;
            entry.sample_1_in_16_zstd19_detail += detail_z as u64;
            entry.sample_1_in_16_zstd19_base += base_z as u64;
        }

        if self.both_parts_count > 0 {
            let sep_z = zstd19_len(&self.separate_p_buf)?;
            let shr_z = zstd19_len(&self.shared_p_buf)?;
            let cmp = &mut telemetry.shared_people_table;
            cmp.sample_1_in_16_both_parts_albums += self.both_parts_count;
            cmp.sample_1_in_16_separate_p_raw += self.separate_p_buf.len() as u64;
            cmp.sample_1_in_16_shared_p_raw += self.shared_p_buf.len() as u64;
            cmp.sample_1_in_16_separate_p_zstd19 += sep_z as u64;
            cmp.sample_1_in_16_shared_p_zstd19 += shr_z as u64;
        }

        if self.multi_edition_count > 0 {
            let pe_z = zstd19_len(&self.per_edition_buf)?;
            let tc_z = zstd19_len(&self.two_cluster_buf)?;
            let cmp = &mut telemetry.two_cluster_vs_per_edition;
            cmp.sample_1_in_32_multi_edition_masters += self.multi_edition_count;
            cmp.sample_1_in_32_per_edition_raw += self.per_edition_buf.len() as u64;
            cmp.sample_1_in_32_two_cluster_raw += self.two_cluster_buf.len() as u64;
            cmp.sample_1_in_32_per_edition_zstd19 += pe_z as u64;
            cmp.sample_1_in_32_two_cluster_zstd19 += tc_z as u64;
        }

        if !self.dup_dc_p_buf.is_empty() {
            telemetry
                .multi_rg_duplication
                .sample_1_in_16_duplicated_dc_p_zstd19 += zstd19_len(&self.dup_dc_p_buf)? as u64;
        }
        Ok(())
    }
}

fn zstd19_len(raw: &[u8]) -> Result<usize, CompilerError> {
    if raw.is_empty() {
        return Ok(0);
    }
    let comp = zstd::stream::encode_all(raw, 19)
        .map_err(|e| CompilerError::io("zstd19_credits_telemetry", e))?;
    Ok(comp.len())
}

/// Encode `(separate_p_json, shared_p_json)` for one album holding both `mb_p`
/// and `dc_p`, measuring the exact raw + zstd delta of unifying the `p` table.
pub fn encode_separate_vs_shared_p_pair(
    mb_p: &MbPart,
    dc_p: &DiscogsPart,
) -> Result<(Vec<u8>, Vec<u8>), CompilerError> {
    let sep = serde_json::to_vec(&json!({ "mb_p": mb_p, "dc_p": dc_p }))
        .map_err(|e| CompilerError::Json(e.to_string()))?;

    // Unify `p` entries by person key (merging other spellings deterministically).
    let mut merged: BTreeMap<String, (String, BTreeSet<String>)> = BTreeMap::new();
    for (k, n, others) in mb_p.p.iter().chain(dc_p.p.iter()) {
        let entry = merged
            .entry(k.clone())
            .or_insert_with(|| (n.clone(), BTreeSet::new()));
        if entry.0 != *n {
            entry.1.insert(n.clone());
        }
        for o in others {
            if *o != entry.0 {
                entry.1.insert(o.clone());
            }
        }
    }
    let shared_p: Vec<PersonEntry> = merged
        .into_iter()
        .map(|(k, (n, others))| (k, n, others.into_iter().collect()))
        .collect();
    let idx_by_key: HashMap<&str, usize> = shared_p
        .iter()
        .enumerate()
        .map(|(i, (k, _, _))| (k.as_str(), i))
        .collect();

    let mb_remap: Vec<usize> = mb_p
        .p
        .iter()
        .map(|(k, _, _)| idx_by_key.get(k.as_str()).copied().unwrap_or(0))
        .collect();
    let dc_remap: Vec<usize> = dc_p
        .p
        .iter()
        .map(|(k, _, _)| idx_by_key.get(k.as_str()).copied().unwrap_or(0))
        .collect();

    let mut mb_re = mb_p.clone();
    mb_re.p.clear();
    for entries in mb_re.c.values_mut() {
        for (p_idx, _) in entries.iter_mut() {
            *p_idx = mb_remap.get(*p_idx).copied().unwrap_or(*p_idx);
        }
    }
    for (_, row) in &mut mb_re.r {
        for entries in row.values_mut() {
            for [p_idx] in entries.iter_mut() {
                *p_idx = mb_remap.get(*p_idx).copied().unwrap_or(*p_idx);
            }
        }
    }

    let mut dc_re = dc_p.clone();
    dc_re.p.clear();
    for sheet in &mut dc_re.s {
        for entries in sheet.values_mut() {
            for (p_idx, _) in entries.iter_mut() {
                *p_idx = dc_remap.get(*p_idx).copied().unwrap_or(*p_idx);
            }
        }
    }

    let shr = serde_json::to_vec(&json!({
        "p": shared_p,
        "mb_p": mb_re,
        "dc_p": dc_re,
    }))
    .map_err(|e| CompilerError::Json(e.to_string()))?;

    Ok((sep, shr))
}

/// Build a compact 2-cluster + studio-fallback precomputed JSON approximation
/// of a multi-edition `DiscogsPart` (top 2 largest track-list clusters + pooled
/// studio-class fallback) for exact byte-cost comparison against per-edition
/// storage.
pub fn encode_two_cluster_fallback(dc_p: &DiscogsPart) -> Result<Vec<u8>, CompilerError> {
    // Group editions by track-list title set, picking top 2 clusters by edition count.
    let mut by_tset: BTreeMap<BTreeSet<String>, Vec<(usize, usize, u64)>> = BTreeMap::new();
    for &(t_idx, s_idx, cnt) in &dc_p.e {
        let tset: BTreeSet<String> = dc_p
            .t
            .get(t_idx)
            .map(|tl| tl.iter().cloned().collect())
            .unwrap_or_default();
        by_tset.entry(tset).or_default().push((t_idx, s_idx, cnt));
    }

    type ClusterRow = (u64, usize, Vec<(usize, usize, u64)>);
    let mut clusters: Vec<ClusterRow> = by_tset
        .into_values()
        .map(|eds| {
            let total: u64 = eds.iter().map(|e| e.2).sum();
            // Pick canonical t_idx with highest count in this cluster.
            let mut t_counts: BTreeMap<usize, u64> = BTreeMap::new();
            for &(ti, _, c) in &eds {
                *t_counts.entry(ti).or_insert(0) += c;
            }
            let canon_t = t_counts
                .into_iter()
                .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
                .map_or(0, |(ti, _)| ti);
            (total, canon_t, eds)
        })
        .collect();
    clusters.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    clusters.truncate(2);

    let mut kept_t: Vec<Vec<String>> = Vec::with_capacity(clusters.len() + 1);
    let mut kept_s: Vec<DiscogsSheet> = Vec::with_capacity(clusters.len() + 1);
    let mut used_people: BTreeSet<usize> = BTreeSet::new();

    for (_, canon_t, eds) in &clusters {
        let target_titles = dc_p.t.get(*canon_t).cloned().unwrap_or_default();
        let consensus = consensus_sheet_for_editions(dc_p, eds, &target_titles, &RoleClass::ALL);
        for entries in consensus.values() {
            for &(pi, _) in entries {
                used_people.insert(pi);
            }
        }
        kept_t.push(target_titles);
        kept_s.push(consensus);
    }

    // Studio-only fallback across all editions, remapped into `union_titles`.
    let mut union_titles: Vec<String> = Vec::new();
    let mut seen_t: BTreeSet<&str> = BTreeSet::new();
    for tl in &dc_p.t {
        for t in tl {
            if seen_t.insert(t.as_str()) {
                union_titles.push(t.clone());
            }
        }
    }
    let fallback = consensus_sheet_for_editions(dc_p, &dc_p.e, &union_titles, &RoleClass::STUDIO);
    for entries in fallback.values() {
        for &(pi, _) in entries {
            used_people.insert(pi);
        }
    }
    kept_t.push(union_titles);
    kept_s.push(fallback);

    // Compact `p` to referenced entries only.
    let remap: HashMap<usize, usize> = used_people
        .iter()
        .enumerate()
        .map(|(new_i, &old_i)| (old_i, new_i))
        .collect();
    let compact_p: Vec<&PersonEntry> = used_people
        .iter()
        .filter_map(|&old_i| dc_p.p.get(old_i))
        .collect();
    for sheet in &mut kept_s {
        for entries in sheet.values_mut() {
            for (pi, _) in entries.iter_mut() {
                *pi = remap.get(pi).copied().unwrap_or(*pi);
            }
        }
    }

    serde_json::to_vec(&json!({
        "a": dc_p.a,
        "p": compact_p,
        "t": kept_t,
        "clusters": kept_s,
    }))
    .map_err(|e| CompilerError::Json(e.to_string()))
}

fn remap_place_to_target(
    place: i64,
    ed_titles: &[String],
    target_title_to_place: &HashMap<&str, i64>,
) -> i64 {
    if place < 0 {
        return place;
    }
    ed_titles
        .get(place as usize)
        .and_then(|title| target_title_to_place.get(title.as_str()).copied())
        .unwrap_or(-1)
}

fn consensus_sheet_for_editions(
    dc_p: &DiscogsPart,
    editions: &[(usize, usize, u64)],
    target_titles: &[String],
    classes: &[RoleClass],
) -> DiscogsSheet {
    let target_title_to_place: HashMap<&str, i64> = target_titles
        .iter()
        .enumerate()
        .map(|(i, title)| (title.as_str(), i as i64))
        .collect();

    let mut out = DiscogsSheet::new();
    for &class in classes {
        let code = class.code();
        let mut denom: u128 = 0;
        let mut votes: BTreeMap<usize, u128> = BTreeMap::new();
        let mut places_votes: BTreeMap<usize, (u128, BTreeMap<i64, u128>)> = BTreeMap::new();

        for &(t_idx, s_idx, cnt) in editions {
            let Some(sheet) = dc_p.s.get(s_idx) else {
                continue;
            };
            let Some(entries) = sheet.get(code) else {
                continue;
            };
            if entries.is_empty() {
                continue;
            }
            let ed_titles = dc_p.t.get(t_idx).map_or(&[][..], Vec::as_slice);
            let c128 = u128::from(cnt);
            denom += c128;

            // Collapse split-role entries for `(class, person)` within this single
            // edition: album-wide (`None`) subsumes track-scoped entries, and
            // track-scoped places remap by normalized track title into `target_titles`.
            let mut per_person: BTreeMap<usize, Option<BTreeSet<i64>>> = BTreeMap::new();
            for (pi, places_opt) in entries {
                match places_opt {
                    None => {
                        per_person.insert(*pi, None);
                    }
                    Some(places) => {
                        let slot = per_person
                            .entry(*pi)
                            .or_insert_with(|| Some(BTreeSet::new()));
                        if let Some(remapped_set) = slot {
                            for &pl in places {
                                let mapped =
                                    remap_place_to_target(pl, ed_titles, &target_title_to_place);
                                remapped_set.insert(mapped);
                            }
                        }
                    }
                }
            }

            for (pi, scope_opt) in per_person {
                *votes.entry(pi).or_insert(0) += c128;
                if let Some(places) = scope_opt {
                    let pv = places_votes.entry(pi).or_default();
                    pv.0 += c128;
                    for pl in places {
                        *pv.1.entry(pl).or_insert(0) += c128;
                    }
                }
            }
        }
        if denom == 0 {
            continue;
        }
        let mut row = Vec::new();
        for (pi, v) in votes {
            if v.saturating_mul(2) >= denom {
                let places_opt = places_votes.get(&pi).and_then(|(scoped_denom, pl_map)| {
                    if *scoped_denom == 0 || scoped_denom.saturating_mul(2) < v {
                        return None;
                    }
                    let kept: Vec<i64> = pl_map
                        .iter()
                        .filter(|(_, vc)| vc.saturating_mul(2) >= *scoped_denom)
                        .map(|(&pl, _)| pl)
                        .collect();
                    (!kept.is_empty()).then_some(kept)
                });
                row.push((pi, places_opt));
            }
        }
        if !row.is_empty() {
            out.insert(code.to_owned(), row);
        }
    }
    out
}

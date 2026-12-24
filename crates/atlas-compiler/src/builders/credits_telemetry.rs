//! What `v1/{gen}/atlas_credits_telemetry.json` says of a build: how many albums have credits
//! and how large those are, by stratum (`linked_mb`, `derived_linked_mb`, `unlinked_mb`,
//! `unlinked_dm`, `standalone_dr`), what the masters of several albums cost, the entries of
//! `people.dc`, and how the links came about.

use std::collections::BTreeMap;

use atlas_format::caps::{MAX_OVERFLOW_PAGE_RAW_BYTES, OVERFLOW_RECORD_THRESHOLD_BYTES};
use atlas_format::records::AlbumRecord;
use serde::{Deserialize, Serialize};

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

/// Exact sizes for one album stratum.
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
}

impl StratumSizing {
    fn add(&mut self, other: &Self) {
        self.album_count += other.album_count;
        self.albums_with_mb_p += other.albums_with_mb_p;
        self.albums_with_dc_p += other.albums_with_dc_p;
        self.albums_with_both_parts += other.albums_with_both_parts;
        self.mb_p_raw_bytes_detail += other.mb_p_raw_bytes_detail;
        self.dc_p_raw_bytes_detail += other.dc_p_raw_bytes_detail;
        self.record_raw_bytes_detail += other.record_raw_bytes_detail;
        self.overflow_gt_48kb_count += other.overflow_gt_48kb_count;
        self.max_mb_p_raw_bytes = self.max_mb_p_raw_bytes.max(other.max_mb_p_raw_bytes);
        self.max_dc_p_raw_bytes = self.max_dc_p_raw_bytes.max(other.max_dc_p_raw_bytes);
        self.max_record_raw_bytes = self.max_record_raw_bytes.max(other.max_record_raw_bytes);
        self.max_overflow_pages = self.max_overflow_pages.max(other.max_overflow_pages);
    }
}

/// What it costs to put a master's `dc_p` in every album it is linked to.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiRgDuplicationTelemetry {
    pub multi_rg_extra_embeddings: u64,
    pub duplicated_dc_p_raw_bytes: u64,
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

    /// Observe one finalized album record.
    pub fn observe_album(
        &mut self,
        stratum: AlbumStratum,
        rec: &AlbumRecord,
        rec_raw_len: usize,
        is_extra_multi_rg_copy: bool,
    ) -> Result<(), CompilerError> {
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

        Ok(())
    }

    /// Adds what was counted album by album in one shard. The rest, such as how many links
    /// there are, is known before the albums are built.
    pub fn add_shard(&mut self, shard: &Self) {
        for (name, sizing) in &shard.strata {
            self.strata.entry(name.clone()).or_default().add(sizing);
        }
        let (to, from) = (&mut self.multi_rg_duplication, &shard.multi_rg_duplication);
        to.multi_rg_extra_embeddings += from.multi_rg_extra_embeddings;
        to.duplicated_dc_p_raw_bytes += from.duplicated_dc_p_raw_bytes;

        let (to, from) = (&mut self.people_dc_rule, &shard.people_dc_rule);
        to.entries_studio_only += from.entries_studio_only;
        to.entries_with_mastering_and_artwork += from.entries_with_mastering_and_artwork;
        to.albums_emitting_studio_only += from.albums_emitting_studio_only;
        to.albums_emitting_with_mastering_and_artwork +=
            from.albums_emitting_with_mastering_and_artwork;

        let (to, from) = (&mut self.derived_links, &shard.derived_links);
        to.derived_albums_gaining_any_studio_class += from.derived_albums_gaining_any_studio_class;
        for (class, gained) in &from.net_new_studio_credit_classes_gained {
            *to.net_new_studio_credit_classes_gained
                .entry(class.clone())
                .or_insert(0) += gained;
        }

        let (to, from) = (&mut self.crosswalk_mn, &shard.crosswalk_mn);
        to.mn_emitted_rgs += from.mn_emitted_rgs;
        to.lone_release_emitted_rgs += from.lone_release_emitted_rgs;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The structs that only shards count in have all their fields written out, so that a new
    /// one does not compile until it is here.
    #[test]
    fn a_shard_adds_all_that_it_counted() {
        let sizing = StratumSizing {
            album_count: 1,
            albums_with_mb_p: 2,
            albums_with_dc_p: 3,
            albums_with_both_parts: 4,
            mb_p_raw_bytes_detail: 5,
            dc_p_raw_bytes_detail: 6,
            record_raw_bytes_detail: 7,
            overflow_gt_48kb_count: 8,
            max_mb_p_raw_bytes: 9,
            max_dc_p_raw_bytes: 10,
            max_record_raw_bytes: 11,
            max_overflow_pages: 12,
        };
        let shard = AtlasCreditsTelemetry {
            strata: BTreeMap::from([(AlbumStratum::LinkedMb.name().to_owned(), sizing)]),
            multi_rg_duplication: MultiRgDuplicationTelemetry {
                multi_rg_extra_embeddings: 13,
                duplicated_dc_p_raw_bytes: 14,
            },
            people_dc_rule: PeopleDcRuleTelemetry {
                entries_studio_only: 15,
                entries_with_mastering_and_artwork: 16,
                albums_emitting_studio_only: 17,
                albums_emitting_with_mastering_and_artwork: 18,
            },
            derived_links: DerivedLinksSummary {
                derived_albums_gaining_any_studio_class: 19,
                net_new_studio_credit_classes_gained: BTreeMap::from([("p".to_owned(), 20)]),
                ..DerivedLinksSummary::default()
            },
            crosswalk_mn: CrosswalkMnTelemetry {
                mn_emitted_rgs: 21,
                lone_release_emitted_rgs: 22,
                ..CrosswalkMnTelemetry::default()
            },
            ..AtlasCreditsTelemetry::default()
        };

        let mut total = AtlasCreditsTelemetry::default();
        total.add_shard(&shard);
        assert_eq!(total, shard);

        total.add_shard(&shard);
        let sizing = &total.strata[AlbumStratum::LinkedMb.name()];
        assert_eq!((sizing.album_count, sizing.max_overflow_pages), (2, 12));
        assert_eq!(total.crosswalk_mn.mn_emitted_rgs, 42);
    }
}

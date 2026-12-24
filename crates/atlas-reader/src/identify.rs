use std::collections::{BTreeMap, BTreeSet};

use atlas_format::dur_ds::{
    DEFAULT_TOL_DS, DurCellKey, DurMatchScore, decode_dur_cell, match_entry_stage3a,
    match_entry_stage3b, ms_to_ds, probe_cells_stage3a, probe_cells_stage3b,
};
use atlas_format::normalize::{
    TitleMatchTier, barcode_title_hash, decode_discid, norm_unicode, normalize_barcode,
    strip_subtitle, strip_trailing_parentheticals, title_query_keys,
};
use atlas_format::records::{AlbumRecord, BarcodeRecord, CdStubRecord, DiscIdRecord, TitleRecord};
use atlas_format::registry::NamespaceId;
use serde::{Deserialize, Serialize};

use crate::{OfflineArchive, ReaderError};

/// One extracted CD DiscID belonging to a folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscIdInput {
    pub disc_id: String,
    #[serde(default)]
    pub audio_exact: bool,
    #[serde(default)]
    pub provisional: bool,
}

/// Identification input for a single album folder.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderQuery {
    pub n_tracks: u32,
    #[serde(default)]
    pub durations_ms: Vec<u64>,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub album: String,
    #[serde(default)]
    pub barcodes: Vec<String>,
    #[serde(default)]
    pub disc_ids: Vec<DiscIdInput>,
}

/// Knobs controlling the Stages 1–4 + 3b identification waterfall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdentifyOptions {
    pub tol_ds: u16,
    pub enable_stage3b: bool,
    pub enable_tag_sanity_check: bool,
    pub compute_exhaustive: bool,
}

impl Default for IdentifyOptions {
    fn default() -> Self {
        Self {
            tol_ds: DEFAULT_TOL_DS,
            enable_stage3b: true,
            enable_tag_sanity_check: true,
            compute_exhaustive: false,
        }
    }
}

/// Policy controlling Stage 4 title-only automatic attachment when a single
/// candidate disagrees on track count (`tc_exact == false`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage4AutoAttachPolicy {
    /// What the reader does: Stage 4 auto-attach requires `tc_exact == true`.
    TrackCountGuarded,
    /// Only for `bench-absent`, to show what the guard is worth: a single title match
    /// attaches even if the track counts disagree.
    Uncorroborated,
}

/// Stage that produced the final identification decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentifyStage {
    Stage1DiscIdUnique,
    Stage1DiscIdXBarcode,
    Stage1DiscIdXTitle,
    Stage1DiscIdMultiTop1,
    Stage2BarcodeUnique,
    Stage3DurUnique,
    Stage3DurXBarcode,
    Stage3DurXTitle,
    Stage3DurMultiTop1,
    Stage4TitleTcUnique,
    Stage4TitleUnique,
    Stage4TitleAmbigTop1,
    Stage3bPitchDurUnique,
    Stage3bPitchDurXBarcode,
    Stage3bPitchDurMultiTop1,
    Unresolved,
}

/// Waterfall outcome for a single folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentifyOutcome {
    /// Canonical album key (`m:<rg_uuid>`, `dm:<id>`, or `dr:<id>`), if any.
    pub chosen_id: Option<String>,
    /// Extracted MusicBrainz release-group UUID when `chosen_id` is `m:<uuid>`.
    pub chosen_rg: Option<String>,
    /// Whether the match passed all automatic-attachment guardrails.
    pub auto_attach: bool,
    pub stage: IdentifyStage,
    /// All canonical IDs consulted before the waterfall terminated.
    pub reachable_candidates: Vec<String>,
    /// Union of canonical IDs across all stages (populated when `compute_exhaustive` is true).
    pub exhaustive_candidates: Vec<String>,
    /// Optional CDStub hint when Stage 1 missed `id/discid` but hit `id/cdstubs`.
    pub cdstub_hint: Option<CdStubRecord>,
    pub blocked_by_truncation: bool,
    pub blocked_by_saturation: bool,
    pub blocked_by_tag_sanity: bool,
}

/// One Stage 1 (`id/discid`) candidate MB release group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stage1Candidate {
    pub rg: String,
    pub n_rels: usize,
    pub only_pos_gt1: bool,
    pub audio_exact: bool,
    pub tc_exact: bool,
}

/// Exhaustive Stage 1 (`id/discid` + `id/cdstubs`) retrieval result.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stage1Retrieval {
    pub candidates: Vec<Stage1Candidate>,
    /// `true` when `> 1` MB RG matched on exact DiscID.
    pub tied: bool,
    pub cdstub_hint: Option<CdStubRecord>,
}

/// One Stage 2 (`id/barcode`) candidate (`m:`, `dm:`, or `dr:`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stage2Candidate {
    pub id: String,
    pub title_match: bool,
    pub tc_exact: bool,
}

/// Exhaustive Stage 2 (`id/barcode`) retrieval result.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stage2Retrieval {
    pub candidates: Vec<Stage2Candidate>,
    pub tied: bool,
}

/// One Stage 3a / Stage 3b (`id/dur_ds`) candidate MB release group.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stage3Candidate {
    pub rg: String,
    pub score: DurMatchScore,
}

/// Exhaustive Stage 3a / Stage 3b (`id/dur_ds`) retrieval result.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stage3Retrieval {
    pub candidates: Vec<Stage3Candidate>,
    pub any_truncated: bool,
    /// `true` when `> 1` RG matched within tolerance.
    pub tied: bool,
}

/// One Stage 4 (`id/title`) candidate (`m:`, `dm:`, or `dr:`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stage4Candidate {
    pub id: String,
    pub tier: TitleMatchTier,
    pub tc_exact: bool,
}

/// Exhaustive Stage 4 (`id/title`) retrieval result.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stage4Retrieval {
    pub candidates: Vec<Stage4Candidate>,
    pub any_truncated: bool,
    pub tied: bool,
}

/// Exhaustive candidate-retrieval output across ALL applicable Stages 1–4 + 3b
/// without short-circuiting or pre-filtering candidates before ranking.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetrievalResult {
    pub stage1_discid: Stage1Retrieval,
    pub stage2_barcode: Stage2Retrieval,
    pub stage3a_dur: Stage3Retrieval,
    pub stage4_title: Stage4Retrieval,
    pub stage3b_pitch: Stage3Retrieval,
    pub effective_artist: String,
    pub effective_album: String,
    /// Sorted deduplicated union of canonical album keys (`m:`, `dm:`, `dr:`)
    /// across all five stages.
    pub all_candidates: Vec<String>,
}

/// Lightweight `ALBUM` tag sanity check comparing a folder's `ALBUM` tag against
/// a candidate album record's canonical title.
///
/// Returns `true` ONLY when both strings are non-empty and strongly disagree
/// (neither contains the other and they share zero normalized tokens).
pub fn album_tag_strongly_disagrees(folder_album: &str, candidate_title: &str) -> bool {
    let f_raw = strip_subtitle(folder_album);
    let c_raw = strip_subtitle(candidate_title);
    let f_norm = norm_unicode(f_raw);
    let c_norm = norm_unicode(c_raw);
    if f_norm.is_empty() || c_norm.is_empty() {
        return false;
    }
    if f_norm == c_norm || f_norm.contains(&c_norm) || c_norm.contains(&f_norm) {
        return false;
    }
    let f_tokens: BTreeSet<&str> = f_norm.split_whitespace().collect();
    let c_tokens: BTreeSet<&str> = c_norm.split_whitespace().collect();
    if f_tokens.is_empty() || c_tokens.is_empty() {
        return false;
    }
    let shared_meaningful = f_tokens
        .intersection(&c_tokens)
        .any(|tok| tok.len() >= 3 || (f_tokens.len() == 1 && c_tokens.len() == 1));
    !shared_meaningful
}

/// Run ALL applicable retrieval stages (`stage1_discid`, `stage2_barcode`,
/// `stage3a_dur`, `stage4_title`, `stage3b_pitch`) WITHOUT short-circuiting and
/// WITHOUT pre-filtering candidates before ranking.
///
/// Callers should prefer `retrieve_candidates` + a shared decision rule over
/// [`identify_folder`], which is a diagnostic wrapper.
pub fn retrieve_candidates(
    archive: &OfflineArchive,
    folder: &FolderQuery,
    opts: &IdentifyOptions,
) -> Result<RetrievalResult, ReaderError> {
    retrieve_candidates_with_hidden_rg(archive, folder, opts, None)
}

/// Same as [`retrieve_candidates`], with an optional `hidden_rg` filter for
/// absent-album testing that logically hides `m:<hidden_rg>` from `id/discid`,
/// `id/barcode`, `id/dur_ds`, `id/title`, and `albums`.
pub fn retrieve_candidates_with_hidden_rg(
    archive: &OfflineArchive,
    folder: &FolderQuery,
    opts: &IdentifyOptions,
    hidden_rg: Option<&str>,
) -> Result<RetrievalResult, ReaderError> {
    let hide = HiddenRgFilter::new(hidden_rg);

    let mut eff_artist = folder.artist.clone();
    let mut eff_album = folder.album.clone();

    // Stage 1: id/discid + id/cdstubs
    let stage1_discid =
        if !folder.disc_ids.is_empty() && archive.has_namespace(NamespaceId::IdDiscId) {
            let s1 = run_stage1(archive, folder, &hide)?;
            if let Some(ref h) = s1.cdstub_hint {
                if eff_artist.trim().is_empty() && !h.a.trim().is_empty() {
                    eff_artist = h.a.clone();
                }
                if eff_album.trim().is_empty() && !h.t.trim().is_empty() {
                    eff_album = h.t.clone();
                }
            }
            s1
        } else {
            Stage1Retrieval::default()
        };

    // Stage 2: id/barcode
    let stage2_barcode =
        if !folder.barcodes.is_empty() && archive.has_namespace(NamespaceId::IdBarcode) {
            run_stage2(archive, folder, &eff_album, &hide)?
        } else {
            Stage2Retrieval::default()
        };

    // Stage 3a: id/dur_ds (`tc >= 3`; `tc == 3` is strictly candidate-only)
    let stage3a_dur =
        if folder.durations_ms.len() >= 3 && archive.has_namespace(NamespaceId::IdDurDs) {
            run_stage3a(archive, &folder.durations_ms, opts.tol_ds, &hide)?
        } else {
            Stage3Retrieval::default()
        };

    // Stage 4: id/title
    let stage4_title = if archive.has_namespace(NamespaceId::IdTitle) {
        run_stage4(archive, &eff_artist, &eff_album, folder.n_tracks, &hide)?
    } else {
        Stage4Retrieval::default()
    };

    // Stage 3b: pitch-normalized id/dur_ds (`tc >= 3`)
    let stage3b_pitch = if opts.enable_stage3b
        && folder.durations_ms.len() >= 3
        && archive.has_namespace(NamespaceId::IdDurDs)
    {
        run_stage3b(archive, &folder.durations_ms, opts.tol_ds, &hide)?
    } else {
        Stage3Retrieval::default()
    };

    let mut all_set: BTreeSet<String> = BTreeSet::new();
    for c in &stage1_discid.candidates {
        all_set.insert(format!("m:{}", c.rg));
    }
    for c in &stage2_barcode.candidates {
        all_set.insert(c.id.clone());
    }
    for c in &stage3a_dur.candidates {
        all_set.insert(format!("m:{}", c.rg));
    }
    for c in &stage4_title.candidates {
        all_set.insert(c.id.clone());
    }
    for c in &stage3b_pitch.candidates {
        all_set.insert(format!("m:{}", c.rg));
    }

    Ok(RetrievalResult {
        stage1_discid,
        stage2_barcode,
        stage3a_dur,
        stage4_title,
        stage3b_pitch,
        effective_artist: eff_artist,
        effective_album: eff_album,
        all_candidates: all_set.into_iter().collect(),
    })
}

/// Apply the shared Stages 1–4 + 3b decision rule to an already-retrieved
/// [`RetrievalResult`] under `policy` (`TrackCountGuarded` or
/// `Uncorroborated`).
pub fn decide_from_retrieval(
    archive: &OfflineArchive,
    folder: &FolderQuery,
    retrieval: &RetrievalResult,
    opts: IdentifyOptions,
    policy: Stage4AutoAttachPolicy,
    hidden_rg: Option<&str>,
) -> Result<IdentifyOutcome, ReaderError> {
    let hide = HiddenRgFilter::new(hidden_rg);
    let mut reachable: BTreeSet<String> = BTreeSet::new();
    let mut chosen_id: Option<String> = None;
    let mut deferred_s1_cand: Option<String> = None;
    let mut auto_attach = false;
    let mut stage = IdentifyStage::Unresolved;
    let cdstub_hint = retrieval.stage1_discid.cdstub_hint.clone();
    let mut blocked_by_truncation = false;
    let mut blocked_by_saturation = false;
    let mut blocked_by_tag_sanity = false;

    let s1 = &retrieval.stage1_discid.candidates;
    let s2 = &retrieval.stage2_barcode.candidates;
    let s3 = &retrieval.stage3a_dur;
    let s4 = &retrieval.stage4_title;
    let s3b = &retrieval.stage3b_pitch;
    let eff_album = &retrieval.effective_album;

    // --- Stage 1: id/discid ---
    if !s1.is_empty() {
        for c in s1 {
            reachable.insert(format!("m:{}", c.rg));
        }
        if s1.len() == 1 {
            let cand = &s1[0];
            let cand_id = format!("m:{}", cand.rg);
            let mut allow_auto = true;

            if cand.only_pos_gt1 {
                for c in &s4.candidates {
                    reachable.insert(c.id.clone());
                }
                if s4.any_truncated {
                    blocked_by_truncation = true;
                }
                let title_confirms =
                    !s4.any_truncated && s4.candidates.iter().any(|t| t.id == cand_id);
                if !title_confirms {
                    allow_auto = false;
                }
            }

            if allow_auto {
                chosen_id = Some(cand_id);
                auto_attach = true;
                stage = IdentifyStage::Stage1DiscIdUnique;
            } else {
                deferred_s1_cand = Some(cand_id);
            }
        } else {
            for c in s2 {
                reachable.insert(c.id.clone());
            }
            let s2_ids: BTreeSet<&str> = s2.iter().map(|c| c.id.as_str()).collect();
            let inter_bc: Vec<&Stage1Candidate> = s1
                .iter()
                .filter(|c| s2_ids.contains(format!("m:{}", c.rg).as_str()))
                .collect();
            if inter_bc.len() == 1 {
                chosen_id = Some(format!("m:{}", inter_bc[0].rg));
                auto_attach = true;
                stage = IdentifyStage::Stage1DiscIdXBarcode;
            } else {
                for c in &s4.candidates {
                    reachable.insert(c.id.clone());
                }
                let s4_ids: BTreeSet<&str> = s4.candidates.iter().map(|c| c.id.as_str()).collect();
                let inter_t: Vec<&Stage1Candidate> = s1
                    .iter()
                    .filter(|c| s4_ids.contains(format!("m:{}", c.rg).as_str()))
                    .collect();
                if inter_t.len() == 1 && !s4.any_truncated {
                    chosen_id = Some(format!("m:{}", inter_t[0].rg));
                    auto_attach = true;
                    stage = IdentifyStage::Stage1DiscIdXTitle;
                } else if let Some(first) = inter_t.first() {
                    if s4.any_truncated {
                        blocked_by_truncation = true;
                    }
                    chosen_id = Some(format!("m:{}", first.rg));
                    auto_attach = false;
                    stage = IdentifyStage::Stage1DiscIdMultiTop1;
                } else {
                    chosen_id = Some(format!("m:{}", s1[0].rg));
                    auto_attach = false;
                    stage = IdentifyStage::Stage1DiscIdMultiTop1;
                }
            }
        }
    }

    // --- Stage 2: id/barcode ---
    if chosen_id.is_none() && !s2.is_empty() {
        for c in s2 {
            reachable.insert(c.id.clone());
        }
        let mb_only: Vec<&Stage2Candidate> = s2.iter().filter(|c| c.id.starts_with("m:")).collect();
        let pool: Vec<&Stage2Candidate> = if !mb_only.is_empty() {
            mb_only
        } else {
            s2.iter().collect()
        };
        let title_confirmed: Vec<&Stage2Candidate> =
            pool.iter().copied().filter(|c| c.title_match).collect();
        let eff = if !title_confirmed.is_empty() {
            title_confirmed
        } else {
            pool
        };
        if eff.len() == 1 {
            chosen_id = Some(eff[0].id.clone());
            auto_attach = true;
            stage = IdentifyStage::Stage2BarcodeUnique;
        }
    }

    // --- Stage 3a: id/dur_ds ---
    if chosen_id.is_none() && !s3.candidates.is_empty() {
        for c in &s3.candidates {
            reachable.insert(format!("m:{}", c.rg));
        }
        let best = &s3.candidates[0];
        let best_id = format!("m:{}", best.rg);
        let is_tc3 = best.score.total_tracks() < 4
            || (!folder.durations_ms.is_empty() && folder.durations_ms.len() < 4);

        if is_tc3 {
            // Three-track duration hits are strictly candidate-only: never
            // auto-attach and never break Stage 4 title ambiguity. When Stage 4
            // has candidates, fall through so Stage 4 applies its own policy.
            if s4.candidates.is_empty() {
                if s3.any_truncated {
                    blocked_by_truncation = true;
                }
                if best.score.saturated_tracks > 0 {
                    blocked_by_saturation = true;
                }
                chosen_id = Some(best_id);
                auto_attach = false;
                stage = IdentifyStage::Stage3DurMultiTop1;
            }
        } else {
            let unique = s3.candidates.len() == 1;
            let mut needs_disambiguation = !unique;

            if s3.any_truncated {
                blocked_by_truncation = true;
                needs_disambiguation = true;
            }
            if !best.score.can_auto_attach() {
                if best.score.saturated_tracks > 0 {
                    blocked_by_saturation = true;
                }
                needs_disambiguation = true;
            }
            if !needs_disambiguation
                && opts.enable_tag_sanity_check
                && !eff_album.trim().is_empty()
                && album_disagrees(archive, &best_id, eff_album, &hide)?
            {
                blocked_by_tag_sanity = true;
                needs_disambiguation = true;
            }

            if !needs_disambiguation {
                chosen_id = Some(best_id);
                auto_attach = true;
                stage = IdentifyStage::Stage3DurUnique;
            } else {
                for c in s2 {
                    reachable.insert(c.id.clone());
                }
                let s2_ids: BTreeSet<&str> = s2.iter().map(|c| c.id.as_str()).collect();
                let inter_bc: Vec<&Stage3Candidate> = s3
                    .candidates
                    .iter()
                    .filter(|c| s2_ids.contains(format!("m:{}", c.rg).as_str()))
                    .collect();
                if inter_bc.len() == 1 && !s3.any_truncated && inter_bc[0].score.can_auto_attach() {
                    chosen_id = Some(format!("m:{}", inter_bc[0].rg));
                    auto_attach = true;
                    stage = IdentifyStage::Stage3DurXBarcode;
                } else {
                    for c in &s4.candidates {
                        reachable.insert(c.id.clone());
                    }
                    let s4_ids: BTreeSet<&str> =
                        s4.candidates.iter().map(|c| c.id.as_str()).collect();
                    let inter_t: Vec<&Stage3Candidate> = s3
                        .candidates
                        .iter()
                        .filter(|c| s4_ids.contains(format!("m:{}", c.rg).as_str()))
                        .collect();
                    if inter_t.len() == 1
                        && !s4.any_truncated
                        && inter_t[0].score.total_tracks() >= 4
                    {
                        chosen_id = Some(format!("m:{}", inter_t[0].rg));
                        auto_attach = true;
                        stage = IdentifyStage::Stage3DurXTitle;
                    } else if let Some(first) = inter_t.first() {
                        if s4.any_truncated {
                            blocked_by_truncation = true;
                        }
                        chosen_id = Some(format!("m:{}", first.rg));
                        auto_attach = false;
                        stage = IdentifyStage::Stage3DurMultiTop1;
                    } else if !blocked_by_tag_sanity {
                        chosen_id = Some(best_id);
                        auto_attach = false;
                        stage = IdentifyStage::Stage3DurMultiTop1;
                    }
                }
            }
        }
    }

    // --- Stage 4: id/title ---
    if chosen_id.is_none() && !s4.candidates.is_empty() {
        for c in &s4.candidates {
            reachable.insert(c.id.clone());
        }
        if s4.any_truncated {
            blocked_by_truncation = true;
        }
        let mb_only: Vec<&Stage4Candidate> = s4
            .candidates
            .iter()
            .filter(|c| c.id.starts_with("m:"))
            .collect();
        let pool: Vec<&Stage4Candidate> = if !mb_only.is_empty() {
            mb_only
        } else {
            s4.candidates.iter().collect()
        };
        let best_tier = pool
            .iter()
            .map(|c| c.tier)
            .min()
            .unwrap_or(TitleMatchTier::TrailingTypeStripped);
        let eff: Vec<&Stage4Candidate> = if best_tier <= TitleMatchTier::SubtitleStripped {
            pool.iter()
                .copied()
                .filter(|c| c.tier <= TitleMatchTier::SubtitleStripped)
                .collect()
        } else {
            pool
        };
        let tc_match: Vec<&Stage4Candidate> = eff.iter().copied().filter(|c| c.tc_exact).collect();
        if tc_match.len() == 1 {
            chosen_id = Some(tc_match[0].id.clone());
            auto_attach = !s4.any_truncated;
            stage = if s4.any_truncated {
                IdentifyStage::Stage4TitleAmbigTop1
            } else {
                IdentifyStage::Stage4TitleTcUnique
            };
        } else if eff.len() == 1 {
            chosen_id = Some(eff[0].id.clone());
            match policy {
                Stage4AutoAttachPolicy::TrackCountGuarded => {
                    // Uncorroborated track-count conflict NEVER auto-attaches!
                    auto_attach = false;
                    stage = if s4.any_truncated {
                        IdentifyStage::Stage4TitleAmbigTop1
                    } else {
                        IdentifyStage::Stage4TitleUnique
                    };
                }
                Stage4AutoAttachPolicy::Uncorroborated => {
                    auto_attach = !s4.any_truncated;
                    stage = if s4.any_truncated {
                        IdentifyStage::Stage4TitleAmbigTop1
                    } else {
                        IdentifyStage::Stage4TitleUnique
                    };
                }
            }
        } else {
            let top = tc_match.first().or_else(|| eff.first());
            if let Some(t) = top {
                chosen_id = Some(t.id.clone());
                auto_attach = false;
                stage = IdentifyStage::Stage4TitleAmbigTop1;
            }
        }
    }

    // --- Stage 3b: Pitch-normalized id/dur_ds fallback ---
    if chosen_id.is_none() && opts.enable_stage3b && !s3b.candidates.is_empty() {
        for c in &s3b.candidates {
            reachable.insert(format!("m:{}", c.rg));
        }
        let best = &s3b.candidates[0];
        let best_id = format!("m:{}", best.rg);
        let mut needs_disambiguation = s3b.candidates.len() != 1;

        if s3b.any_truncated {
            blocked_by_truncation = true;
            needs_disambiguation = true;
        }
        if !best.score.can_auto_attach() {
            if best.score.saturated_tracks > 0 {
                blocked_by_saturation = true;
            }
            needs_disambiguation = true;
        }
        if !needs_disambiguation
            && opts.enable_tag_sanity_check
            && !eff_album.trim().is_empty()
            && album_disagrees(archive, &best_id, eff_album, &hide)?
        {
            blocked_by_tag_sanity = true;
            needs_disambiguation = true;
        }

        if !needs_disambiguation {
            chosen_id = Some(best_id);
            auto_attach = true;
            stage = IdentifyStage::Stage3bPitchDurUnique;
        } else {
            for c in s2 {
                reachable.insert(c.id.clone());
            }
            let s2_ids: BTreeSet<&str> = s2.iter().map(|c| c.id.as_str()).collect();
            let inter_bc: Vec<&Stage3Candidate> = s3b
                .candidates
                .iter()
                .filter(|c| s2_ids.contains(format!("m:{}", c.rg).as_str()))
                .collect();
            if inter_bc.len() == 1 && !s3b.any_truncated && inter_bc[0].score.can_auto_attach() {
                chosen_id = Some(format!("m:{}", inter_bc[0].rg));
                auto_attach = true;
                stage = IdentifyStage::Stage3bPitchDurXBarcode;
            } else {
                chosen_id = Some(best_id);
                auto_attach = false;
                stage = IdentifyStage::Stage3bPitchDurMultiTop1;
            }
        }
    }

    if chosen_id.is_none()
        && let Some(cand_id) = deferred_s1_cand
    {
        chosen_id = Some(cand_id);
        auto_attach = false;
        stage = IdentifyStage::Stage1DiscIdMultiTop1;
    }

    let chosen_rg = chosen_id
        .as_deref()
        .and_then(|id| id.strip_prefix("m:"))
        .map(ToString::to_string);

    let exhaustive_candidates = if opts.compute_exhaustive {
        retrieval.all_candidates.clone()
    } else {
        Vec::new()
    };

    Ok(IdentifyOutcome {
        chosen_id,
        chosen_rg,
        auto_attach,
        stage,
        reachable_candidates: reachable.into_iter().collect(),
        exhaustive_candidates,
        cdstub_hint,
        blocked_by_truncation,
        blocked_by_saturation,
        blocked_by_tag_sanity,
    })
}

/// Runs retrieval and the decision in one call, for diagnostics.
///
/// Enforces the track-count guard on Stage 4 (`tc_exact` required for Stage 4
/// auto-attach) and treats `tc == 3` duration hits as strictly candidate-only.
/// New callers should use [`retrieve_candidates`] + a shared decision rule
/// (such as [`decide_from_retrieval`]) rather than this lazy-stage wrapper.
pub fn identify_folder(
    archive: &OfflineArchive,
    folder: &FolderQuery,
    opts: IdentifyOptions,
) -> Result<IdentifyOutcome, ReaderError> {
    let retrieval = retrieve_candidates(archive, folder, &opts)?;
    decide_from_retrieval(
        archive,
        folder,
        &retrieval,
        opts,
        Stage4AutoAttachPolicy::TrackCountGuarded,
        None,
    )
}

#[derive(Debug, Default)]
struct HiddenRgFilter {
    rg_uuid: Option<String>,
    album_key: Option<String>,
}

impl HiddenRgFilter {
    fn new(hidden_rg: Option<&str>) -> Self {
        let Some(raw) = hidden_rg else {
            return Self::default();
        };
        let stripped = raw.trim().strip_prefix("m:").unwrap_or(raw.trim());
        if stripped.is_empty() {
            return Self::default();
        }
        let lower = stripped.to_ascii_lowercase();
        let album_key = format!("m:{lower}");
        Self {
            rg_uuid: Some(lower),
            album_key: Some(album_key),
        }
    }

    fn hides_rg(&self, rg: &str) -> bool {
        self.rg_uuid
            .as_deref()
            .is_some_and(|h| h.eq_ignore_ascii_case(rg))
    }

    fn hides_album_key(&self, id: &str) -> bool {
        self.album_key
            .as_deref()
            .is_some_and(|h| h.eq_ignore_ascii_case(id))
    }
}

fn album_disagrees(
    archive: &OfflineArchive,
    album_key: &str,
    folder_album: &str,
    hide: &HiddenRgFilter,
) -> Result<bool, ReaderError> {
    if hide.hides_album_key(album_key) || !archive.has_namespace(NamespaceId::Albums) {
        return Ok(false);
    }
    let Some(rec): Option<AlbumRecord> =
        archive.get_json(NamespaceId::Albums, album_key.as_bytes())?
    else {
        return Ok(false);
    };
    Ok(album_tag_strongly_disagrees(folder_album, &rec.t))
}

fn run_stage1(
    archive: &OfflineArchive,
    folder: &FolderQuery,
    hide: &HiddenRgFilter,
) -> Result<Stage1Retrieval, ReaderError> {
    struct Acc {
        rels: BTreeSet<String>,
        positions: BTreeSet<u32>,
        audio_exact: bool,
        tc_exact: bool,
    }
    let mut by_rg: BTreeMap<String, Acc> = BTreeMap::new();
    let mut cdstub: Option<CdStubRecord> = None;

    for disc in folder.disc_ids.iter().filter(|d| !d.provisional) {
        let Ok(key_bytes) = decode_discid(&disc.disc_id) else {
            continue;
        };
        let mut matched_disc = false;
        if let Some(rec) = archive.get_json::<DiscIdRecord>(NamespaceId::IdDiscId, &key_bytes)? {
            for cand in rec.c {
                if hide.hides_rg(&cand.rg) {
                    continue;
                }
                matched_disc = true;
                let entry = by_rg.entry(cand.rg).or_insert_with(|| Acc {
                    rels: BTreeSet::new(),
                    positions: BTreeSet::new(),
                    audio_exact: false,
                    tc_exact: false,
                });
                entry.rels.insert(cand.r);
                entry.positions.insert(cand.mp);
                entry.audio_exact |= disc.audio_exact;
                entry.tc_exact |= cand.tc == folder.n_tracks;
            }
        }
        if !matched_disc && cdstub.is_none() && archive.has_namespace(NamespaceId::IdCdStubs) {
            cdstub = archive.get_json::<CdStubRecord>(NamespaceId::IdCdStubs, &key_bytes)?;
        }
    }

    let mut ranked: Vec<Stage1Candidate> = by_rg
        .into_iter()
        .map(|(rg, acc)| Stage1Candidate {
            rg,
            n_rels: acc.rels.len(),
            only_pos_gt1: !acc.positions.is_empty() && acc.positions.iter().all(|&p| p > 1),
            audio_exact: acc.audio_exact,
            tc_exact: acc.tc_exact,
        })
        .collect();
    ranked.sort_by(|a, b| {
        (!a.audio_exact)
            .cmp(&(!b.audio_exact))
            .then_with(|| (!a.tc_exact).cmp(&(!b.tc_exact)))
            .then_with(|| b.n_rels.cmp(&a.n_rels))
            .then_with(|| a.rg.cmp(&b.rg))
    });
    let tied = ranked.len() > 1;
    Ok(Stage1Retrieval {
        candidates: ranked,
        tied,
        cdstub_hint: cdstub,
    })
}

fn run_stage2(
    archive: &OfflineArchive,
    folder: &FolderQuery,
    eff_album: &str,
    hide: &HiddenRgFilter,
) -> Result<Stage2Retrieval, ReaderError> {
    let mut title_hashes: BTreeSet<String> = BTreeSet::new();
    for variant in [
        eff_album,
        strip_trailing_parentheticals(eff_album),
        strip_subtitle(eff_album),
    ] {
        if let Some(th) = barcode_title_hash(variant) {
            title_hashes.insert(th);
        }
    }

    let mut by_id: BTreeMap<String, Stage2Candidate> = BTreeMap::new();
    let mut seen_bcs = BTreeSet::new();
    for raw_bc in &folder.barcodes {
        let Some(norm_bc) = normalize_barcode(raw_bc) else {
            continue;
        };
        if !seen_bcs.insert(norm_bc.clone()) {
            continue;
        }
        let Some(rec) =
            archive.get_json::<BarcodeRecord>(NamespaceId::IdBarcode, norm_bc.as_bytes())?
        else {
            continue;
        };
        for cand in rec.c {
            if hide.hides_album_key(&cand.id) {
                continue;
            }
            let th_ok = cand.th.as_deref().is_some_and(|h| title_hashes.contains(h));
            let tc_ok = cand.tc.contains(&folder.n_tracks);
            by_id
                .entry(cand.id.clone())
                .and_modify(|e| {
                    e.title_match |= th_ok;
                    e.tc_exact |= tc_ok;
                })
                .or_insert(Stage2Candidate {
                    id: cand.id,
                    title_match: th_ok,
                    tc_exact: tc_ok,
                });
        }
    }

    let mut out: Vec<Stage2Candidate> = by_id.into_values().collect();
    out.sort_by(|a, b| {
        source_priority(&a.id)
            .cmp(&source_priority(&b.id))
            .then_with(|| (!a.title_match).cmp(&(!b.title_match)))
            .then_with(|| (!a.tc_exact).cmp(&(!b.tc_exact)))
            .then_with(|| a.id.cmp(&b.id))
    });
    let tied = out.len() > 1;
    Ok(Stage2Retrieval {
        candidates: out,
        tied,
    })
}

fn run_stage3a(
    archive: &OfflineArchive,
    durations_ms: &[u64],
    tol_ds: u16,
    hide: &HiddenRgFilter,
) -> Result<Stage3Retrieval, ReaderError> {
    let q_ds: Vec<u16> = durations_ms.iter().map(|&ms| ms_to_ds(ms)).collect();
    let query_cell = DurCellKey::from_durs_ds(&q_ds)?;
    let probe_keys = probe_cells_stage3a(&q_ds, tol_ds)?;
    run_dur_probes(
        archive,
        &q_ds,
        Some(query_cell),
        &probe_keys,
        hide,
        |q, e| match_entry_stage3a(q, e, tol_ds),
    )
}

fn run_stage3b(
    archive: &OfflineArchive,
    durations_ms: &[u64],
    tol_ds: u16,
    hide: &HiddenRgFilter,
) -> Result<Stage3Retrieval, ReaderError> {
    let q_ds: Vec<u16> = durations_ms.iter().map(|&ms| ms_to_ds(ms)).collect();
    let probe_keys = probe_cells_stage3b(&q_ds)?;
    run_dur_probes(archive, &q_ds, None, &probe_keys, hide, |q, e| {
        match_entry_stage3b(q, e, tol_ds)
    })
}

fn run_dur_probes<M>(
    archive: &OfflineArchive,
    q_ds: &[u16],
    query_cell: Option<DurCellKey>,
    probe_keys: &[DurCellKey],
    hide: &HiddenRgFilter,
    matcher: M,
) -> Result<Stage3Retrieval, ReaderError>
where
    M: Fn(&[u16], &atlas_format::dur_ds::DurEntry) -> Option<DurMatchScore>,
{
    let mut best_by_rg: BTreeMap<String, DurMatchScore> = BTreeMap::new();
    let mut any_truncated = false;

    for key in probe_keys {
        let key_bytes = key.to_bytes();
        let Some(body) = archive.get_raw(NamespaceId::IdDurDs, &key_bytes)? else {
            continue;
        };
        let cell = decode_dur_cell(key, &body)?;
        let mut cell_matched = false;

        for entry in &cell.entries {
            let rg = entry.rg_uuid_string();
            if hide.hides_rg(&rg) {
                continue;
            }
            if let Some(score) = matcher(q_ds, entry) {
                cell_matched = true;
                best_by_rg
                    .entry(rg)
                    .and_modify(|prev| {
                        if (score.max_diff_ds, score.sum_diff_ds)
                            < (prev.max_diff_ds, prev.sum_diff_ds)
                        {
                            *prev = score;
                        }
                    })
                    .or_insert(score);
            }
        }

        if cell.truncated && (cell_matched || query_cell == Some(*key)) {
            any_truncated = true;
        }
    }

    let mut cands: Vec<Stage3Candidate> = best_by_rg
        .into_iter()
        .map(|(rg, score)| Stage3Candidate { rg, score })
        .collect();
    cands.sort_by(|a, b| {
        a.score
            .max_diff_ds
            .cmp(&b.score.max_diff_ds)
            .then_with(|| a.score.sum_diff_ds.cmp(&b.score.sum_diff_ds))
            .then_with(|| a.rg.cmp(&b.rg))
    });
    let tied = cands.len() > 1;

    Ok(Stage3Retrieval {
        candidates: cands,
        any_truncated,
        tied,
    })
}

fn consult_stage4_key(
    archive: &OfflineArchive,
    key_bytes: &[u8],
    tier: TitleMatchTier,
    n_tracks: u32,
    hide: &HiddenRgFilter,
    by_id: &mut BTreeMap<String, Stage4Candidate>,
    any_truncated: &mut bool,
) -> Result<(), ReaderError> {
    let Some(rec) = archive.get_json::<TitleRecord>(NamespaceId::IdTitle, key_bytes)? else {
        return Ok(());
    };
    if rec.truncated {
        *any_truncated = true;
    }
    for cand in rec.c {
        if hide.hides_album_key(&cand.id) {
            continue;
        }
        let tc_ok = cand.tc.contains(&n_tracks);
        by_id
            .entry(cand.id.clone())
            .and_modify(|e| {
                if tier < e.tier {
                    e.tier = tier;
                }
                e.tc_exact |= tc_ok;
            })
            .or_insert(Stage4Candidate {
                id: cand.id,
                tier,
                tc_exact: tc_ok,
            });
    }
    Ok(())
}

fn run_stage4(
    archive: &OfflineArchive,
    artist: &str,
    album: &str,
    n_tracks: u32,
    hide: &HiddenRgFilter,
) -> Result<Stage4Retrieval, ReaderError> {
    let query_keys = title_query_keys(artist, album);
    let mut by_id: BTreeMap<String, Stage4Candidate> = BTreeMap::new();
    let mut any_truncated = false;

    for (key_bytes, tier) in &query_keys {
        if *tier != TitleMatchTier::TrailingTypeStripped {
            consult_stage4_key(
                archive,
                key_bytes,
                *tier,
                n_tracks,
                hide,
                &mut by_id,
                &mut any_truncated,
            )?;
        }
    }

    if by_id.is_empty() {
        for (key_bytes, tier) in &query_keys {
            if *tier == TitleMatchTier::TrailingTypeStripped {
                consult_stage4_key(
                    archive,
                    key_bytes,
                    *tier,
                    n_tracks,
                    hide,
                    &mut by_id,
                    &mut any_truncated,
                )?;
            }
        }
    }

    let mut cands: Vec<Stage4Candidate> = by_id.into_values().collect();
    cands.sort_by(|a, b| {
        source_priority(&a.id)
            .cmp(&source_priority(&b.id))
            .then_with(|| a.tier.cmp(&b.tier))
            .then_with(|| (!a.tc_exact).cmp(&(!b.tc_exact)))
            .then_with(|| a.id.cmp(&b.id))
    });
    let tied = cands.len() > 1;
    Ok(Stage4Retrieval {
        candidates: cands,
        any_truncated,
        tied,
    })
}

fn source_priority(id: &str) -> u8 {
    if id.starts_with("m:") {
        0
    } else if id.starts_with("dm:") {
        1
    } else {
        2
    }
}

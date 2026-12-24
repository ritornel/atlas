#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use atlas_reader::{
    DiscIdInput, FolderQuery, IdentifyOptions, OfflineArchive, Stage4AutoAttachPolicy,
    compare_archives, decide_from_retrieval, identify_folder, list_links, render_album_card,
    render_person_card, retrieve_candidates, retrieve_candidates_with_hidden_rg,
};
use clap::{Args, Parser, Subcommand};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Parser)]
#[command(
    name = "atlas-reader",
    about = "Static Metadata Atlas v1 offline verifier & reader"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Cryptographically verify manifest, blobs, and shards in a local archive.
    Verify(VerifyArgs),
    /// Run the Stages 1–4 + 3b identification benchmark against pristine folder fixtures.
    BenchPristine(BenchPristineArgs),
    /// Run exhaustive Present + Absent (`hidden_rg`) retrieval & false-attach benchmarks.
    BenchAbsent(BenchAbsentArgs),
    /// Render a plain-text album or person card from a local archive.
    Inspect(InspectArgs),
    /// Compare two builds record by record: prints a summary and writes `diffs.tsv`.
    Compare(CompareArgs),
    /// List what ties a build's albums to Discogs, in `album_links.tsv` and `redirects.tsv`.
    Links(LinksArgs),
}

#[derive(Debug, Args)]
struct CompareArgs {
    old_archive: String,
    new_archive: String,
    #[arg(long)]
    out_dir: PathBuf,
}

#[derive(Debug, Args)]
struct LinksArgs {
    archive_dir: String,
    #[arg(long)]
    r#gen: Option<String>,
    #[arg(long)]
    out_dir: PathBuf,
}

#[derive(Debug, Args)]
struct VerifyArgs {
    archive_dir: String,
    #[arg(long)]
    r#gen: Option<String>,
    #[arg(long, conflicts_with = "all")]
    sample: Option<usize>,
    #[arg(long, conflicts_with = "sample")]
    all: bool,
}

#[derive(Debug, Args)]
struct BenchPristineArgs {
    archive_dir: String,
    #[arg(long)]
    r#gen: Option<String>,
    #[arg(long)]
    folders: PathBuf,
    #[arg(long)]
    discids: PathBuf,
    #[arg(long)]
    out: Option<PathBuf>,
    #[arg(long)]
    exhaustive: bool,
    #[arg(long)]
    no_tag_sanity: bool,
    #[arg(long)]
    dump_misses: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct BenchAbsentArgs {
    /// Path (or `file://` URI) to the local Atlas archive root.
    #[arg(long)]
    archive: String,
    #[arg(long)]
    r#gen: Option<String>,
    #[arg(long)]
    folders: PathBuf,
    #[arg(long)]
    discids: Option<PathBuf>,
    #[arg(long)]
    out: Option<PathBuf>,
    #[arg(long)]
    no_tag_sanity: bool,
}

#[derive(Debug, Args)]
struct InspectArgs {
    archive_dir: String,
    #[arg(long)]
    r#gen: Option<String>,
    #[arg(long, conflicts_with = "person", required_unless_present = "person")]
    album: Option<String>,
    #[arg(long, conflicts_with = "album", required_unless_present = "album")]
    person: Option<String>,
}

/// One folder of `--folders`, a JSON list. `known_rg` is the MusicBrainz release group that is
/// known to be right; folders without one only count as matched or not.
#[derive(Debug, Deserialize)]
struct PristineFolderRow {
    n_tracks: u32,
    #[serde(default)]
    durations_ms: Vec<u64>,
    #[serde(default)]
    artist: String,
    #[serde(default)]
    album: String,
    #[serde(default)]
    barcodes: Vec<String>,
    #[serde(default)]
    known_rg: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct PristineDiscEntry {
    disc_id: String,
    #[serde(default)]
    audio_exact: bool,
    #[serde(default)]
    provisional: bool,
}

/// What `--discids` has for one folder, under its place in `--folders` (`"0"`, `"1"`, …).
#[derive(Debug, Deserialize, Default)]
struct PristineDiscFolder {
    #[serde(default)]
    discs: Vec<PristineDiscEntry>,
    #[serde(default)]
    cue_barcodes: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum PristineDiscIdsFile {
    Wrapped {
        by_folder_idx: HashMap<String, PristineDiscFolder>,
    },
    Flat(HashMap<String, PristineDiscFolder>),
}

#[derive(Debug, Serialize)]
struct BenchReport {
    generation_id: String,
    manifest_blake3: String,
    total_folders: usize,
    known_folders: usize,
    known_auto_correct: usize,
    known_auto_false: usize,
    known_top1_correct: usize,
    known_reachable_recall: usize,
    known_exhaustive_recall: Option<usize>,
    known_non_mb_auto: usize,
    known_non_mb_non_auto: usize,
    known_unresolved: usize,
    unknown_matched: usize,
    stage_counts: BTreeMap<String, usize>,
    shards_read: u64,
    distinct_shards_touched: usize,
    shard_wire_bytes: u64,
    shard_decompressed_bytes: u64,
    elapsed_ms: f64,
}

#[derive(Debug, Default, Serialize)]
struct StageDistStats {
    non_empty_folders: usize,
    tied_folders: usize,
    tie_rate: f64,
    cand_p50: usize,
    cand_p95: usize,
    cand_max: usize,
    cand_mean: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    known_recall: Option<usize>,
}

#[derive(Debug, Serialize)]
struct PresentModeSummary {
    known_folders: usize,
    exhaustive_recall: usize,
    exhaustive_recall_rate: f64,
    tc3_known_folders: usize,
    tc3_recalled_by_dur: usize,
    tc3_exclusive_recall_lift: usize,
    tc_guarded_auto_correct: usize,
    tc_guarded_auto_false: usize,
    unguarded_auto_correct: usize,
    unguarded_auto_false: usize,
    stages: BTreeMap<String, StageDistStats>,
    total_candidates: StageDistStats,
}

#[derive(Debug, Serialize)]
struct AbsentModeSummary {
    known_folders: usize,
    unguarded_false_attach_count: usize,
    unguarded_false_attach_by_stage: BTreeMap<String, usize>,
    tc_guarded_false_attach_count: usize,
    tc_guarded_false_attach_by_stage: BTreeMap<String, usize>,
    stages: BTreeMap<String, StageDistStats>,
    total_candidates: StageDistStats,
}

#[derive(Debug, Serialize)]
struct BenchAbsentReport {
    generation_id: String,
    manifest_blake3: String,
    total_folders: usize,
    present: PresentModeSummary,
    absent: AbsentModeSummary,
    elapsed_ms: f64,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let res = match cli.command {
        Command::Verify(args) => cmd_verify(args),
        Command::BenchPristine(args) => cmd_bench_pristine(args),
        Command::BenchAbsent(args) => cmd_bench_absent(args),
        Command::Inspect(args) => cmd_inspect(args),
        Command::Compare(args) => cmd_compare(args),
        Command::Links(args) => cmd_links(args),
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn cmd_verify(args: VerifyArgs) -> Result<(), String> {
    let t0 = Instant::now();
    let archive = OfflineArchive::open(&args.archive_dir, args.r#gen.as_deref(), None)
        .map_err(|e| e.to_string())?;
    let (dicts_ok, blobs_ok) = archive.verify_manifest_blobs().map_err(|e| e.to_string())?;

    let namespaces = archive.manifest().known_namespaces();
    let mut shards_checked = 0usize;
    let mut records_checked = 0usize;
    let mut overflows_checked = 0usize;

    let sample_per_ns = if args.all {
        None
    } else {
        Some(args.sample.unwrap_or(64))
    };

    for (ns, meta) in &namespaces {
        let sids: Vec<u32> = match sample_per_ns {
            None => (0..meta.n_shards).collect(),
            Some(k) => deterministic_sample_sids(meta.n_shards, k, ns.as_u16()),
        };
        shards_checked += sids.len();
        let (records, overflows) = sids
            .into_par_iter()
            .map(|sid| match archive.verify_shard(*ns, sid) {
                Ok(st) => Ok((st.record_count, st.overflow_count)),
                Err(e) => Err(format!("{} shard {sid:05x}: {e}", ns.path())),
            })
            .try_reduce(|| (0, 0), |a, b| Ok((a.0 + b.0, a.1 + b.1)))?;
        records_checked += records;
        overflows_checked += overflows;
    }

    let stats = archive.stats();
    println!(
        "OK gen={} manifest={} namespaces={} dicts={} blobs={} shards={} records={} \
         overflows={} wire_bytes={} elapsed_ms={:.2}",
        archive.generation_id(),
        hex::encode(archive.manifest_blake3()),
        namespaces.len(),
        dicts_ok,
        blobs_ok,
        shards_checked,
        records_checked,
        overflows_checked,
        stats.shard_wire_bytes + stats.blob_wire_bytes,
        t0.elapsed().as_secs_f64() * 1000.0,
    );
    Ok(())
}

fn deterministic_sample_sids(n_shards: u32, count: usize, salt: u16) -> Vec<u32> {
    if count >= n_shards as usize {
        return (0..n_shards).collect();
    }
    let mut out = Vec::with_capacity(count);
    let mut seen = std::collections::BTreeSet::new();
    let mut nonce = 0u64;
    while out.len() < count {
        let mut h = blake3::Hasher::new();
        h.update(&salt.to_le_bytes());
        h.update(&nonce.to_le_bytes());
        let b = h.finalize();
        let bytes = b.as_bytes();
        let sid = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) & (n_shards - 1);
        if seen.insert(sid) {
            out.push(sid);
        }
        nonce += 1;
    }
    out.sort_unstable();
    out
}

fn load_discids_map(path: &PathBuf) -> Result<HashMap<String, PristineDiscFolder>, String> {
    let discids_raw =
        fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    match serde_json::from_str::<PristineDiscIdsFile>(&discids_raw)
        .map_err(|e| format!("parsing discids JSON: {e}"))?
    {
        PristineDiscIdsFile::Wrapped { by_folder_idx } => Ok(by_folder_idx),
        PristineDiscIdsFile::Flat(m) => Ok(m),
    }
}

fn build_folder_query(
    idx: usize,
    row: &PristineFolderRow,
    discids_map: &HashMap<String, PristineDiscFolder>,
) -> FolderQuery {
    let mut barcodes = row.barcodes.clone();
    let mut disc_ids = Vec::new();
    if let Some(info) = discids_map.get(&idx.to_string()) {
        barcodes.extend(info.cue_barcodes.iter().cloned());
        for d in &info.discs {
            disc_ids.push(DiscIdInput {
                disc_id: d.disc_id.clone(),
                audio_exact: d.audio_exact,
                provisional: d.provisional,
            });
        }
    }
    FolderQuery {
        n_tracks: row.n_tracks,
        durations_ms: row.durations_ms.clone(),
        artist: row.artist.clone(),
        album: row.album.clone(),
        barcodes,
        disc_ids,
    }
}

fn cmd_bench_pristine(args: BenchPristineArgs) -> Result<(), String> {
    let t0 = Instant::now();
    let archive = OfflineArchive::open(&args.archive_dir, args.r#gen.as_deref(), None)
        .map_err(|e| e.to_string())?;

    let folders_raw = fs::read_to_string(&args.folders)
        .map_err(|e| format!("reading {}: {e}", args.folders.display()))?;
    let folders: Vec<PristineFolderRow> =
        serde_json::from_str(&folders_raw).map_err(|e| format!("parsing folders JSON: {e}"))?;
    let discids_map = load_discids_map(&args.discids)?;

    let opts = IdentifyOptions {
        compute_exhaustive: args.exhaustive,
        enable_tag_sanity_check: !args.no_tag_sanity,
        ..IdentifyOptions::default()
    };

    let mut known_folders = 0usize;
    let mut known_auto_correct = 0usize;
    let mut known_auto_false = 0usize;
    let mut known_top1_correct = 0usize;
    let mut known_reachable_recall = 0usize;
    let mut known_exhaustive_recall = 0usize;
    let mut known_non_mb_auto = 0usize;
    let mut known_non_mb_non_auto = 0usize;
    let mut known_unresolved = 0usize;
    let mut unknown_matched = 0usize;
    let mut stage_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut misses_dump: Vec<serde_json::Value> = Vec::new();

    for (idx, row) in folders.iter().enumerate() {
        let query = build_folder_query(idx, row, &discids_map);
        let outcome = identify_folder(&archive, &query, opts).map_err(|e| e.to_string())?;
        let stage_name = format!("{:?}", outcome.stage);
        *stage_counts.entry(stage_name).or_insert(0) += 1;

        if let Some(ref known_rg) = row.known_rg {
            known_folders += 1;
            let known_key = format!("m:{known_rg}");
            let in_reachable = outcome.reachable_candidates.iter().any(|c| c == &known_key);
            if in_reachable {
                known_reachable_recall += 1;
            }
            if args.exhaustive
                && outcome
                    .exhaustive_candidates
                    .iter()
                    .any(|c| c == &known_key)
            {
                known_exhaustive_recall += 1;
            }
            let mut record_miss_kind: Option<&'static str> = None;
            match outcome.chosen_rg.as_deref() {
                Some(rg) => {
                    if rg == known_rg {
                        known_top1_correct += 1;
                        if outcome.auto_attach {
                            known_auto_correct += 1;
                        }
                    } else if outcome.auto_attach {
                        known_auto_false += 1;
                        record_miss_kind = Some("known_auto_false");
                    } else {
                        record_miss_kind = Some("known_top1_wrong_non_auto");
                    }
                }
                None => {
                    if outcome.chosen_id.is_some() {
                        if outcome.auto_attach {
                            known_non_mb_auto += 1;
                            record_miss_kind = Some("known_non_mb_auto");
                        } else {
                            known_non_mb_non_auto += 1;
                            record_miss_kind = Some("known_non_mb_non_auto");
                        }
                    } else {
                        known_unresolved += 1;
                        record_miss_kind = Some("known_unresolved");
                    }
                }
            }
            if !in_reachable && record_miss_kind.is_none() {
                record_miss_kind = Some("known_not_reachable");
            }
            if args.dump_misses.is_some()
                && let Some(kind) = record_miss_kind
            {
                misses_dump.push(serde_json::json!({
                    "idx": idx,
                    "kind": kind,
                    "in_reachable": in_reachable,
                    "known_rg": known_rg,
                    "chosen_id": outcome.chosen_id,
                    "auto_attach": outcome.auto_attach,
                    "stage": format!("{:?}", outcome.stage),
                    "blocked_by_tag_sanity": outcome.blocked_by_tag_sanity,
                    "reachable_count": outcome.reachable_candidates.len(),
                }));
            }
        } else if outcome.chosen_id.is_some() {
            unknown_matched += 1;
        }
    }

    if let Some(ref dump_path) = args.dump_misses {
        let dump_json = serde_json::to_string_pretty(&misses_dump).map_err(|e| e.to_string())?;
        fs::write(dump_path, &dump_json)
            .map_err(|e| format!("writing {}: {e}", dump_path.display()))?;
    }

    let stats = archive.stats();
    let report = BenchReport {
        generation_id: archive.generation_id().to_string(),
        manifest_blake3: hex::encode(archive.manifest_blake3()),
        total_folders: folders.len(),
        known_folders,
        known_auto_correct,
        known_auto_false,
        known_top1_correct,
        known_reachable_recall,
        known_exhaustive_recall: args.exhaustive.then_some(known_exhaustive_recall),
        known_non_mb_auto,
        known_non_mb_non_auto,
        known_unresolved,
        unknown_matched,
        stage_counts,
        shards_read: stats.shards_read,
        distinct_shards_touched: stats.distinct_shards_touched,
        shard_wire_bytes: stats.shard_wire_bytes,
        shard_decompressed_bytes: stats.shard_decompressed_bytes,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    };

    let json = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
    if let Some(out_path) = args.out {
        fs::write(&out_path, &json).map_err(|e| format!("writing {}: {e}", out_path.display()))?;
    }
    println!("{json}");
    Ok(())
}

#[derive(Default)]
struct StageAccum {
    counts: Vec<usize>,
    non_empty: usize,
    tied: usize,
    recall: usize,
}

impl StageAccum {
    fn observe(&mut self, count: usize, tied: bool, recalled: bool) {
        self.counts.push(count);
        if count > 0 {
            self.non_empty += 1;
        }
        if tied {
            self.tied += 1;
        }
        if recalled {
            self.recall += 1;
        }
    }

    fn finish(mut self, include_recall: bool) -> StageDistStats {
        let n = self.counts.len();
        self.counts.sort_unstable();
        let (p50, p95, max, mean) = if n == 0 {
            (0, 0, 0, 0.0)
        } else {
            let sum: usize = self.counts.iter().sum();
            (
                self.counts[n / 2],
                self.counts[(n.saturating_sub(1)) * 95 / 100],
                self.counts[n - 1],
                sum as f64 / n as f64,
            )
        };
        StageDistStats {
            non_empty_folders: self.non_empty,
            tied_folders: self.tied,
            tie_rate: if n == 0 {
                0.0
            } else {
                self.tied as f64 / n as f64
            },
            cand_p50: p50,
            cand_p95: p95,
            cand_max: max,
            cand_mean: mean,
            known_recall: include_recall.then_some(self.recall),
        }
    }
}

fn cmd_bench_absent(args: BenchAbsentArgs) -> Result<(), String> {
    let t0 = Instant::now();
    let archive = OfflineArchive::open(&args.archive, args.r#gen.as_deref(), None)
        .map_err(|e| e.to_string())?;

    let folders_raw = fs::read_to_string(&args.folders)
        .map_err(|e| format!("reading {}: {e}", args.folders.display()))?;
    let folders: Vec<PristineFolderRow> =
        serde_json::from_str(&folders_raw).map_err(|e| format!("parsing folders JSON: {e}"))?;
    let discids_map = match args.discids.as_ref() {
        Some(p) => load_discids_map(p)?,
        None => HashMap::new(),
    };

    let opts = IdentifyOptions {
        compute_exhaustive: true,
        enable_tag_sanity_check: !args.no_tag_sanity,
        ..IdentifyOptions::default()
    };

    let stage_names = [
        "stage1_discid",
        "stage2_barcode",
        "stage3a_dur",
        "stage4_title",
        "stage3b_pitch",
    ];
    let mut p_stages: BTreeMap<&str, StageAccum> = stage_names
        .iter()
        .map(|&s| (s, StageAccum::default()))
        .collect();
    let mut p_total = StageAccum::default();
    let mut a_stages: BTreeMap<&str, StageAccum> = stage_names
        .iter()
        .map(|&s| (s, StageAccum::default()))
        .collect();
    let mut a_total = StageAccum::default();

    let mut known_folders = 0usize;
    let mut p_exhaustive_recall = 0usize;
    let mut tc3_known_folders = 0usize;
    let mut tc3_recalled_by_dur = 0usize;
    let mut tc3_exclusive_recall_lift = 0usize;
    let mut p_tc_auto_ok = 0usize;
    let mut p_tc_auto_false = 0usize;
    let mut p_un_auto_ok = 0usize;
    let mut p_un_auto_false = 0usize;

    let mut a_un_false = 0usize;
    let mut a_un_by_stage: BTreeMap<String, usize> = BTreeMap::new();
    let mut a_tc_false = 0usize;
    let mut a_tc_by_stage: BTreeMap<String, usize> = BTreeMap::new();

    for (idx, row) in folders.iter().enumerate() {
        let Some(ref known_rg) = row.known_rg else {
            continue;
        };
        known_folders += 1;
        let known_key = format!("m:{known_rg}");
        let query = build_folder_query(idx, row, &discids_map);

        // --- Present mode (full archive) ---
        let p_ret = retrieve_candidates(&archive, &query, &opts).map_err(|e| e.to_string())?;
        let s1_hit = p_ret
            .stage1_discid
            .candidates
            .iter()
            .any(|c| c.rg == *known_rg);
        let s2_hit = p_ret
            .stage2_barcode
            .candidates
            .iter()
            .any(|c| c.id == known_key);
        let s3a_hit = p_ret
            .stage3a_dur
            .candidates
            .iter()
            .any(|c| c.rg == *known_rg);
        let s4_hit = p_ret
            .stage4_title
            .candidates
            .iter()
            .any(|c| c.id == known_key);
        let s3b_hit = p_ret
            .stage3b_pitch
            .candidates
            .iter()
            .any(|c| c.rg == *known_rg);
        let any_hit = p_ret.all_candidates.iter().any(|id| id == &known_key);

        if any_hit {
            p_exhaustive_recall += 1;
        }
        if query.durations_ms.len() == 3 {
            tc3_known_folders += 1;
            if s3a_hit || s3b_hit {
                tc3_recalled_by_dur += 1;
                if !s1_hit && !s2_hit && !s4_hit {
                    tc3_exclusive_recall_lift += 1;
                }
            }
        }

        if let Some(acc) = p_stages.get_mut("stage1_discid") {
            acc.observe(
                p_ret.stage1_discid.candidates.len(),
                p_ret.stage1_discid.tied,
                s1_hit,
            );
        }
        if let Some(acc) = p_stages.get_mut("stage2_barcode") {
            acc.observe(
                p_ret.stage2_barcode.candidates.len(),
                p_ret.stage2_barcode.tied,
                s2_hit,
            );
        }
        if let Some(acc) = p_stages.get_mut("stage3a_dur") {
            acc.observe(
                p_ret.stage3a_dur.candidates.len(),
                p_ret.stage3a_dur.tied,
                s3a_hit,
            );
        }
        if let Some(acc) = p_stages.get_mut("stage4_title") {
            acc.observe(
                p_ret.stage4_title.candidates.len(),
                p_ret.stage4_title.tied,
                s4_hit,
            );
        }
        if let Some(acc) = p_stages.get_mut("stage3b_pitch") {
            acc.observe(
                p_ret.stage3b_pitch.candidates.len(),
                p_ret.stage3b_pitch.tied,
                s3b_hit,
            );
        }
        p_total.observe(
            p_ret.all_candidates.len(),
            p_ret.all_candidates.len() > 1,
            any_hit,
        );

        let p_dec_tc = decide_from_retrieval(
            &archive,
            &query,
            &p_ret,
            opts,
            Stage4AutoAttachPolicy::TrackCountGuarded,
            None,
        )
        .map_err(|e| e.to_string())?;
        if p_dec_tc.auto_attach {
            if p_dec_tc.chosen_rg.as_deref() == Some(known_rg.as_str()) {
                p_tc_auto_ok += 1;
            } else {
                p_tc_auto_false += 1;
            }
        }
        let p_dec_un = decide_from_retrieval(
            &archive,
            &query,
            &p_ret,
            opts,
            Stage4AutoAttachPolicy::Uncorroborated,
            None,
        )
        .map_err(|e| e.to_string())?;
        if p_dec_un.auto_attach {
            if p_dec_un.chosen_rg.as_deref() == Some(known_rg.as_str()) {
                p_un_auto_ok += 1;
            } else {
                p_un_auto_false += 1;
            }
        }

        // --- Absent mode (logically hide `m:<known_rg>` from every namespace) ---
        let a_ret = retrieve_candidates_with_hidden_rg(&archive, &query, &opts, Some(known_rg))
            .map_err(|e| e.to_string())?;
        if let Some(acc) = a_stages.get_mut("stage1_discid") {
            acc.observe(
                a_ret.stage1_discid.candidates.len(),
                a_ret.stage1_discid.tied,
                false,
            );
        }
        if let Some(acc) = a_stages.get_mut("stage2_barcode") {
            acc.observe(
                a_ret.stage2_barcode.candidates.len(),
                a_ret.stage2_barcode.tied,
                false,
            );
        }
        if let Some(acc) = a_stages.get_mut("stage3a_dur") {
            acc.observe(
                a_ret.stage3a_dur.candidates.len(),
                a_ret.stage3a_dur.tied,
                false,
            );
        }
        if let Some(acc) = a_stages.get_mut("stage4_title") {
            acc.observe(
                a_ret.stage4_title.candidates.len(),
                a_ret.stage4_title.tied,
                false,
            );
        }
        if let Some(acc) = a_stages.get_mut("stage3b_pitch") {
            acc.observe(
                a_ret.stage3b_pitch.candidates.len(),
                a_ret.stage3b_pitch.tied,
                false,
            );
        }
        a_total.observe(
            a_ret.all_candidates.len(),
            a_ret.all_candidates.len() > 1,
            false,
        );

        let a_dec_un = decide_from_retrieval(
            &archive,
            &query,
            &a_ret,
            opts,
            Stage4AutoAttachPolicy::Uncorroborated,
            Some(known_rg),
        )
        .map_err(|e| e.to_string())?;
        if a_dec_un.auto_attach {
            a_un_false += 1;
            *a_un_by_stage
                .entry(format!("{:?}", a_dec_un.stage))
                .or_insert(0) += 1;
        }

        let a_dec_tc = decide_from_retrieval(
            &archive,
            &query,
            &a_ret,
            opts,
            Stage4AutoAttachPolicy::TrackCountGuarded,
            Some(known_rg),
        )
        .map_err(|e| e.to_string())?;
        if a_dec_tc.auto_attach {
            a_tc_false += 1;
            *a_tc_by_stage
                .entry(format!("{:?}", a_dec_tc.stage))
                .or_insert(0) += 1;
        }
    }

    let present_stages: BTreeMap<String, StageDistStats> = p_stages
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.finish(true)))
        .collect();
    let absent_stages: BTreeMap<String, StageDistStats> = a_stages
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.finish(false)))
        .collect();

    let report = BenchAbsentReport {
        generation_id: archive.generation_id().to_string(),
        manifest_blake3: hex::encode(archive.manifest_blake3()),
        total_folders: folders.len(),
        present: PresentModeSummary {
            known_folders,
            exhaustive_recall: p_exhaustive_recall,
            exhaustive_recall_rate: if known_folders == 0 {
                0.0
            } else {
                p_exhaustive_recall as f64 / known_folders as f64
            },
            tc3_known_folders,
            tc3_recalled_by_dur,
            tc3_exclusive_recall_lift,
            tc_guarded_auto_correct: p_tc_auto_ok,
            tc_guarded_auto_false: p_tc_auto_false,
            unguarded_auto_correct: p_un_auto_ok,
            unguarded_auto_false: p_un_auto_false,
            stages: present_stages,
            total_candidates: p_total.finish(true),
        },
        absent: AbsentModeSummary {
            known_folders,
            unguarded_false_attach_count: a_un_false,
            unguarded_false_attach_by_stage: a_un_by_stage,
            tc_guarded_false_attach_count: a_tc_false,
            tc_guarded_false_attach_by_stage: a_tc_by_stage,
            stages: absent_stages,
            total_candidates: a_total.finish(false),
        },
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    };

    let json = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
    if let Some(out_path) = args.out {
        fs::write(&out_path, &json).map_err(|e| format!("writing {}: {e}", out_path.display()))?;
    }
    println!("{json}");
    Ok(())
}

fn cmd_inspect(args: InspectArgs) -> Result<(), String> {
    let archive = OfflineArchive::open(&args.archive_dir, args.r#gen.as_deref(), None)
        .map_err(|e| e.to_string())?;
    let rendered = if let Some(album_key) = args.album {
        render_album_card(&archive, &album_key).map_err(|e| e.to_string())?
    } else if let Some(person_key) = args.person {
        render_person_card(&archive, &person_key).map_err(|e| e.to_string())?
    } else {
        return Err("either --album or --person is required".into());
    };
    print!("{rendered}");
    Ok(())
}

fn cmd_compare(args: CompareArgs) -> Result<(), String> {
    let open = |dir: &str| OfflineArchive::open(dir, None, None).map_err(|e| e.to_string());
    let (old, new) = (open(&args.old_archive)?, open(&args.new_archive)?);
    let mut diffs = create(&args.out_dir, "diffs.tsv")?;
    let totals = compare_archives(&old, &new, &mut diffs).map_err(|e| e.to_string())?;
    diffs.flush().map_err(|e| e.to_string())?;
    println!(
        "namespace\tshards\tsame_shards\told\tnew\tchanged\tadded\tremoved\told_bytes\tnew_bytes"
    );
    for (ns, d) in totals {
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            ns.path(),
            d.shards,
            d.same_shards,
            d.old_records,
            d.new_records,
            d.changed,
            d.added,
            d.removed,
            d.old_wire_bytes,
            d.new_wire_bytes,
        );
    }
    Ok(())
}

fn cmd_links(args: LinksArgs) -> Result<(), String> {
    let archive = OfflineArchive::open(&args.archive_dir, args.r#gen.as_deref(), None)
        .map_err(|e| e.to_string())?;
    let mut albums = create(&args.out_dir, "album_links.tsv")?;
    let mut redirects = create(&args.out_dir, "redirects.tsv")?;
    list_links(&archive, &mut albums, &mut redirects).map_err(|e| e.to_string())?;
    albums.flush().map_err(|e| e.to_string())?;
    redirects.flush().map_err(|e| e.to_string())
}

fn create(dir: &Path, name: &str) -> Result<BufWriter<File>, String> {
    let path = dir.join(name);
    fs::create_dir_all(dir)
        .and_then(|()| File::create(&path))
        .map(|file| BufWriter::with_capacity(1 << 20, file))
        .map_err(|e| format!("writing {}: {e}", path.display()))
}

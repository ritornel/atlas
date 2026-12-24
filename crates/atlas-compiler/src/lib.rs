#![forbid(unsafe_code)]

//! Streaming Rust full-planet compiler for Static Metadata Atlas v1.
//!
//! Compiles all 11 active Layer 1 + Layer 2 namespaces (`album_extra` is
//! reserved/deprecated in favor of `mb_p`/`dc_p` parts on `albums`)
//! into verifiable `RMA1` shards with inline BLAKE3 Merkle proofs,
//! content-addressed `zstd` blobs, transitive blob ledger (`gen_blobs.txt`),
//! publish-time headroom census (`census.json`), and full-planet credit
//! telemetry (`atlas_credits_telemetry.json`).

pub mod bench_churn;
pub mod builders;
pub mod census;
pub mod code_link_verdicts;
pub mod code_links;
pub mod discogs_xml;
pub mod error;
pub mod frag_io;
pub mod helpers;
pub mod link_log;
pub mod lookups;
pub mod parquet_io;
pub mod pg;
pub mod set_credits;
pub mod shard_writer;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use atlas_format::AtlasFormatError;
use atlas_format::caps::{ATLAS_UNICODE_VERSION, CLIENT_MAX_SCHEMA, CorpusCensus};
use atlas_format::codec::ObjectClass;
use atlas_format::manifest::{BlobMeta, Manifest, NamespaceMeta, validate_generation_id};
use atlas_format::registry::NamespaceId;

use crate::builders::acousticbrainz::build_acousticbrainz;
use crate::builders::albums::build_albums;
use crate::builders::barcode::build_barcode;
use crate::builders::cdstubs::build_cdstubs;
use crate::builders::derived_links::{DerivedLinksMap, LinkOverrides, compute_derived_links};
use crate::builders::discid::build_discid;
use crate::builders::dur_ds::build_dur_ds;
use crate::builders::gid_redirects::build_gid_redirects;
use crate::builders::link_steps::{LEFT_OUT, StepLink};
use crate::builders::muziekweb::build_muziekweb;
use crate::builders::people::build_people;
use crate::builders::redirects::build_redirects;
use crate::builders::title::build_title;
use crate::census::{BuildCensusReport, DurDsTelemetry, NamespaceStats};
use crate::code_link_verdicts::{CodeLinkVerdicts, LiveVerdicts};
use crate::error::CompilerError;
use crate::helpers::{UrlFilterCounts, read_current_rss_kb, sha256_file, write_atomic};
use crate::link_log::LinkLog;
use crate::lookups::{CrosswalkMnTelemetry, LookupNeeds, SharedLookups};
use crate::pg::PgClient;
use crate::shard_writer::BlobStore;

/// All 11 active namespaces supported by the Atlas v1 compiler
/// (`NamespaceId::AlbumExtra` is reserved/deprecated and never emitted).
pub const COMPILER_NAMESPACES: &[NamespaceId] = &[
    NamespaceId::Albums,
    NamespaceId::People,
    NamespaceId::IdDiscId,
    NamespaceId::IdCdStubs,
    NamespaceId::IdBarcode,
    NamespaceId::IdDurDs,
    NamespaceId::IdTitle,
    NamespaceId::Redirects,
    NamespaceId::GidRedirects,
    NamespaceId::Layer2Muziekweb,
    NamespaceId::Layer2AcousticBrainz,
];

/// Full compiler configuration for a generation build.
#[derive(Debug, Clone)]
pub struct CompileConfig {
    pub out_dir: PathBuf,
    pub work_dir: PathBuf,
    pub generation: String,
    pub zstd_level: i32,
    pub psql_cmd: String,
    pub discogs_artists_xml: Option<PathBuf>,
    pub discogs_releases_xml: Option<PathBuf>,
    pub link_overrides: Option<PathBuf>,
    pub code_link_verdicts: Option<PathBuf>,
    pub mb_parquet_dir: Option<PathBuf>,
    pub id_inputs_dir: Option<PathBuf>,
    pub wikidata_tsv: Option<PathBuf>,
    pub muziekweb_nt: Option<PathBuf>,
    pub acousticbrainz_rows: Option<PathBuf>,
    pub link_log: Option<PathBuf>,
    pub namespaces: Vec<NamespaceId>,
    pub allow_census_fail: bool,
    pub created_at_unix: Option<i64>,
}

/// Parse a `--namespaces` CSV argument (`"all"` or comma-separated namespace paths).
pub fn parse_namespace_list(raw: &str) -> Result<Vec<NamespaceId>, CompilerError> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("all") {
        return Ok(COMPILER_NAMESPACES.to_vec());
    }
    let mut set = BTreeSet::new();
    for part in trimmed.split(',') {
        let name = part.trim();
        if name.is_empty() {
            continue;
        }
        let ns = match name {
            "albums" => NamespaceId::Albums,
            "album_extra" => {
                return Err(CompilerError::InvalidArgs(
                    "namespace 'album_extra' is reserved/deprecated (replaced by \
                     credit parts on 'albums')"
                        .into(),
                ));
            }
            "people" => NamespaceId::People,
            "id/discid" => NamespaceId::IdDiscId,
            "id/cdstubs" => NamespaceId::IdCdStubs,
            "id/barcode" => NamespaceId::IdBarcode,
            "id/dur_ds" => NamespaceId::IdDurDs,
            "id/title" => NamespaceId::IdTitle,
            "redirects" => NamespaceId::Redirects,
            "gid_redirects" => NamespaceId::GidRedirects,
            "layer2/muziekweb" => NamespaceId::Layer2Muziekweb,
            "layer2/acousticbrainz" => NamespaceId::Layer2AcousticBrainz,
            other => {
                return Err(CompilerError::InvalidArgs(format!(
                    "unknown namespace '{other}'"
                )));
            }
        };
        set.insert(ns);
    }
    if set.is_empty() {
        return Err(CompilerError::InvalidArgs(
            "at least one namespace must be selected".into(),
        ));
    }
    if set.contains(&NamespaceId::People) && !set.contains(&NamespaceId::Albums) {
        return Err(CompilerError::InvalidArgs(
            "compiling 'people' requires 'albums' so credits are inverted from the authoritative \
             album credit builder"
                .into(),
        ));
    }
    Ok(set.into_iter().collect())
}

/// Execute a complete Atlas v1 compilation run according to `cfg`.
pub fn run_compile(cfg: &CompileConfig) -> Result<BuildCensusReport, CompilerError> {
    let t_total = Instant::now();
    validate_generation_id(&cfg.generation)?;

    let has = |ns: NamespaceId| cfg.namespaces.contains(&ns);
    validate_required_inputs(cfg, &has)?;

    let link_overrides = match cfg.link_overrides.as_deref() {
        Some(path) => LinkOverrides::load_file(path)?,
        None => LinkOverrides::default(),
    };
    let code_link_verdicts = match cfg.code_link_verdicts.as_deref() {
        Some(path) => CodeLinkVerdicts::load_file(path)?,
        None => CodeLinkVerdicts::default(),
    };

    if cfg.link_log.is_some() && !has(NamespaceId::Albums) {
        return Err(CompilerError::InvalidArgs(
            "the link log is written with 'albums', which is not among the namespaces".into(),
        ));
    }
    let link_log = LinkLog::create(cfg.link_log.as_deref())?;

    let mut input_lockfile = compute_input_lockfile(cfg)?;

    fs::create_dir_all(&cfg.out_dir)
        .map_err(|e| CompilerError::io(cfg.out_dir.display().to_string(), e))?;
    fs::create_dir_all(&cfg.work_dir)
        .map_err(|e| CompilerError::io(cfg.work_dir.display().to_string(), e))?;

    let gen_dir = cfg.out_dir.join("v1").join(&cfg.generation);
    if gen_dir.join("manifest.json").exists() {
        return Err(CompilerError::InvalidArgs(format!(
            "generation '{}' already has a published manifest.json; refusing in-place overwrite",
            cfg.generation
        )));
    }
    fs::create_dir_all(&gen_dir)
        .map_err(|e| CompilerError::io(gen_dir.display().to_string(), e))?;

    let blob_store = BlobStore::new(&cfg.out_dir)?;
    let pg = PgClient::new(&cfg.psql_cmd);
    if namespaces_use_pg(&cfg.namespaces) {
        record_pg_provenance(&pg, &mut input_lockfile)?;
    }

    let mut stage_timings: BTreeMap<String, f64> = BTreeMap::new();
    let mut ns_metas: BTreeMap<String, NamespaceMeta> = BTreeMap::new();
    let mut ns_stats: BTreeMap<String, NamespaceStats> = BTreeMap::new();
    let mut manifest_blobs: BTreeMap<String, BlobMeta> = BTreeMap::new();
    let mut total_census = CorpusCensus::default();
    let mut max_discography_untruncated = 0usize;
    let mut truncated_discography_lists = 0u64;
    let mut url_filter_counts = UrlFilterCounts::default();
    let mut dur_ds_telemetry: Option<DurDsTelemetry> = None;
    let mut peak_rss_kb = read_current_rss_kb();
    let update_rss = |peak: &mut Option<u64>| {
        if let Some(cur) = read_current_rss_kb() {
            *peak = Some(peak.map_or(cur, |p| p.max(cur)));
        }
    };

    // What several namespaces look up.
    let needs = LookupNeeds::for_namespaces(&cfg.namespaces);
    let t_lk = Instant::now();
    let lookups =
        SharedLookups::load(&pg, needs, cfg.wikidata_tsv.as_deref(), &code_link_verdicts)?;
    let lk_secs = t_lk.elapsed().as_secs_f64();
    stage_timings.insert("shared_lookups".into(), lk_secs);
    update_rss(&mut peak_rss_kb);
    eprintln!(
        "[atlas-compiler] shared_lookups done in {lk_secs:.1}s (rss={} MiB)",
        peak_rss_kb.unwrap_or(0) / 1024
    );

    // Derive links between MusicBrainz albums and Discogs entries.
    let needs_derived = has(NamespaceId::Albums)
        || has(NamespaceId::Redirects)
        || has(NamespaceId::IdBarcode)
        || has(NamespaceId::IdTitle);
    let derived_links = if needs_derived {
        let t_dl = Instant::now();
        let dl = compute_derived_links(&pg, &lookups, &link_overrides, LEFT_OUT, &cfg.work_dir)?;
        let dl_secs = t_dl.elapsed().as_secs_f64();
        stage_timings.insert("derived_links".into(), dl_secs);
        update_rss(&mut peak_rss_kb);
        eprintln!(
            "[atlas-compiler] derived_links: accepted={} (dm={} dr={} force={}) in {dl_secs:.1}s",
            dl.summary.total_accepted,
            dl.summary.accepted_auto_dm,
            dl.summary.accepted_auto_dr,
            dl.summary.accepted_override_force,
        );
        dl
    } else {
        DerivedLinksMap::default()
    };

    // Emit MB vocabulary blobs when loaded.
    if !lookups.vocab_mb_attrs.is_empty() {
        let bytes = serde_json::to_vec(&lookups.vocab_mb_attrs)
            .map_err(|e| CompilerError::Json(e.to_string()))?;
        let meta = blob_store.write_blob(&bytes, cfg.zstd_level, ObjectClass::MetaBlob)?;
        manifest_blobs.insert("vocab_mb_attrs".into(), meta);
    }
    if !lookups.vocab_mb_link_types.is_empty() {
        let bytes = serde_json::to_vec(&lookups.vocab_mb_link_types)
            .map_err(|e| CompilerError::Json(e.to_string()))?;
        let meta = blob_store.write_blob(&bytes, cfg.zstd_level, ObjectClass::MetaBlob)?;
        manifest_blobs.insert("vocab_mb_link_types".into(), meta);
    }

    // 1. gid_redirects (0x000A)
    if has(NamespaceId::GidRedirects) {
        let id_dir = cfg.id_inputs_dir.as_deref().ok_or_else(|| {
            CompilerError::InvalidArgs("--id-inputs-dir is required for gid_redirects".into())
        })?;
        let t = Instant::now();
        let (meta, stats, c) = build_gid_redirects(
            &pg,
            id_dir,
            &cfg.out_dir,
            &cfg.work_dir,
            &cfg.generation,
            cfg.zstd_level,
            &blob_store,
        )?;
        record_ns(
            NamespaceId::GidRedirects,
            meta,
            stats,
            c,
            t,
            &mut ns_metas,
            &mut ns_stats,
            &mut total_census,
            &mut stage_timings,
        );
        update_rss(&mut peak_rss_kb);
    }

    // 2. redirects (0x0009)
    if has(NamespaceId::Redirects) {
        let t = Instant::now();
        let (meta, stats, c) = build_redirects(
            &pg,
            &lookups,
            &derived_links,
            &cfg.out_dir,
            &cfg.work_dir,
            &cfg.generation,
            cfg.zstd_level,
            &blob_store,
        )?;
        record_ns(
            NamespaceId::Redirects,
            meta,
            stats,
            c,
            t,
            &mut ns_metas,
            &mut ns_stats,
            &mut total_census,
            &mut stage_timings,
        );
        update_rss(&mut peak_rss_kb);
    }

    // 3. id/discid (0x0004)
    if has(NamespaceId::IdDiscId) {
        let id_dir = cfg.id_inputs_dir.as_deref().ok_or_else(|| {
            CompilerError::InvalidArgs("--id-inputs-dir is required for id/discid".into())
        })?;
        let t = Instant::now();
        let (meta, stats, c) = build_discid(
            &pg,
            id_dir,
            &cfg.out_dir,
            &cfg.work_dir,
            &cfg.generation,
            cfg.zstd_level,
            &blob_store,
        )?;
        record_ns(
            NamespaceId::IdDiscId,
            meta,
            stats,
            c,
            t,
            &mut ns_metas,
            &mut ns_stats,
            &mut total_census,
            &mut stage_timings,
        );
        update_rss(&mut peak_rss_kb);
    }

    // 4. id/cdstubs (0x0005)
    if has(NamespaceId::IdCdStubs) {
        let id_dir = cfg.id_inputs_dir.as_deref().ok_or_else(|| {
            CompilerError::InvalidArgs("--id-inputs-dir is required for id/cdstubs".into())
        })?;
        let t = Instant::now();
        let (meta, stats, c) = build_cdstubs(
            id_dir,
            &cfg.out_dir,
            &cfg.work_dir,
            &cfg.generation,
            cfg.zstd_level,
            &blob_store,
        )?;
        record_ns(
            NamespaceId::IdCdStubs,
            meta,
            stats,
            c,
            t,
            &mut ns_metas,
            &mut ns_stats,
            &mut total_census,
            &mut stage_timings,
        );
        update_rss(&mut peak_rss_kb);
    }

    // 5. id/dur_ds (0x0007)
    if has(NamespaceId::IdDurDs) {
        let t = Instant::now();
        let (meta, stats, c, dur_tel) = build_dur_ds(
            &pg,
            &cfg.out_dir,
            &cfg.work_dir,
            &cfg.generation,
            cfg.zstd_level,
            &blob_store,
        )?;
        dur_ds_telemetry = Some(dur_tel);
        record_ns(
            NamespaceId::IdDurDs,
            meta,
            stats,
            c,
            t,
            &mut ns_metas,
            &mut ns_stats,
            &mut total_census,
            &mut stage_timings,
        );
        update_rss(&mut peak_rss_kb);
    }

    // 6. albums (0x0001) + inverted people fragments + credit telemetry
    let mut people_frags_dir = None;
    let mut credited_dc_artists = std::collections::HashSet::new();
    let mut emitted_standalone_rids = None;
    let mut credits_telemetry = None;
    if has(NamespaceId::Albums) {
        let t = Instant::now();
        let res = build_albums(
            &pg,
            &lookups,
            &derived_links,
            cfg.mb_parquet_dir.as_deref(),
            cfg.discogs_releases_xml.as_deref(),
            link_log,
            has(NamespaceId::People),
            &cfg.out_dir,
            &cfg.work_dir,
            &cfg.generation,
            cfg.zstd_level,
            &blob_store,
        )?;
        let (meta, stats, c) = res.albums;
        record_ns(
            NamespaceId::Albums,
            meta,
            stats,
            c,
            t,
            &mut ns_metas,
            &mut ns_stats,
            &mut total_census,
            &mut stage_timings,
        );
        people_frags_dir = res.people_frags_dir;
        credited_dc_artists = res.credited_dc_artists;
        emitted_standalone_rids = Some(res.emitted_standalone_rids);
        url_filter_counts.merge(res.url_filter_counts);
        let mut ct = res.credits_telemetry;
        ct.dur_ds = dur_ds_telemetry.clone();
        credits_telemetry = Some(ct);
        update_rss(&mut peak_rss_kb);
    }

    // 7. people (0x0003)
    if has(NamespaceId::People) {
        let frags_dir = people_frags_dir.ok_or_else(|| {
            CompilerError::InvalidArgs(
                "compiling 'people' requires 'albums' so credits are inverted from the \
                 authoritative album credit builder"
                    .into(),
            )
        })?;
        let t = Instant::now();
        let p_out = build_people(
            &pg,
            &lookups,
            cfg.mb_parquet_dir.as_deref(),
            cfg.discogs_artists_xml.as_deref(),
            frags_dir,
            credited_dc_artists,
            &cfg.out_dir,
            &cfg.work_dir,
            &cfg.generation,
            cfg.zstd_level,
            &blob_store,
        )?;
        max_discography_untruncated =
            max_discography_untruncated.max(p_out.max_discography_untruncated);
        truncated_discography_lists =
            truncated_discography_lists.saturating_add(p_out.truncated_discography_lists);
        url_filter_counts.merge(p_out.url_filter_counts);
        record_ns(
            NamespaceId::People,
            p_out.meta,
            p_out.stats,
            p_out.census,
            t,
            &mut ns_metas,
            &mut ns_stats,
            &mut total_census,
            &mut stage_timings,
        );
        update_rss(&mut peak_rss_kb);
    }

    // 8. id/barcode (0x0006)
    if has(NamespaceId::IdBarcode) {
        let t = Instant::now();
        let (meta, stats, c) = build_barcode(
            &pg,
            &lookups,
            &derived_links,
            emitted_standalone_rids.as_ref(),
            &cfg.out_dir,
            &cfg.work_dir,
            &cfg.generation,
            cfg.zstd_level,
            &blob_store,
        )?;
        record_ns(
            NamespaceId::IdBarcode,
            meta,
            stats,
            c,
            t,
            &mut ns_metas,
            &mut ns_stats,
            &mut total_census,
            &mut stage_timings,
        );
        update_rss(&mut peak_rss_kb);
    }

    // 9. id/title (0x0008)
    if has(NamespaceId::IdTitle) {
        let t = Instant::now();
        let (meta, stats, c) = build_title(
            &pg,
            &lookups,
            &derived_links,
            emitted_standalone_rids.as_ref(),
            &cfg.out_dir,
            &cfg.work_dir,
            &cfg.generation,
            cfg.zstd_level,
            &blob_store,
        )?;
        record_ns(
            NamespaceId::IdTitle,
            meta,
            stats,
            c,
            t,
            &mut ns_metas,
            &mut ns_stats,
            &mut total_census,
            &mut stage_timings,
        );
        update_rss(&mut peak_rss_kb);
    }
    drop(emitted_standalone_rids);

    // 10. layer2/muziekweb (0x0010)
    if has(NamespaceId::Layer2Muziekweb) {
        let mw_nt = cfg.muziekweb_nt.as_deref().ok_or_else(|| {
            CompilerError::InvalidArgs("--muziekweb-nt is required for layer2/muziekweb".into())
        })?;
        let t = Instant::now();
        let mw_out = build_muziekweb(
            mw_nt,
            &lookups,
            &cfg.out_dir,
            &cfg.work_dir,
            &cfg.generation,
            cfg.zstd_level,
            &blob_store,
        )?;
        if let Some(vocab) = mw_out.vocab_blob {
            manifest_blobs.insert("vocab_mw_genres".into(), vocab);
        }
        record_ns(
            NamespaceId::Layer2Muziekweb,
            mw_out.meta,
            mw_out.stats,
            mw_out.census,
            t,
            &mut ns_metas,
            &mut ns_stats,
            &mut total_census,
            &mut stage_timings,
        );
        update_rss(&mut peak_rss_kb);
    }

    // 11. layer2/acousticbrainz (0x0011)
    if has(NamespaceId::Layer2AcousticBrainz) {
        let ab_path = cfg.acousticbrainz_rows.as_deref().ok_or_else(|| {
            CompilerError::InvalidArgs(
                "--acousticbrainz-rows is required for layer2/acousticbrainz".into(),
            )
        })?;
        let t = Instant::now();
        let (meta, stats, c) = build_acousticbrainz(
            ab_path,
            Some(&pg),
            cfg.id_inputs_dir.as_deref(),
            &cfg.out_dir,
            &cfg.work_dir,
            &cfg.generation,
            cfg.zstd_level,
            &blob_store,
        )?;
        record_ns(
            NamespaceId::Layer2AcousticBrainz,
            meta,
            stats,
            c,
            t,
            &mut ns_metas,
            &mut ns_stats,
            &mut total_census,
            &mut stage_timings,
        );
        update_rss(&mut peak_rss_kb);
    }

    let created_at_unix = cfg.created_at_unix.unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    });

    // Validate manifest in memory before evaluating the publish gate.
    let manifest = Manifest {
        schema_version: CLIENT_MAX_SCHEMA,
        generation_id: cfg.generation.clone(),
        unicode_version: ATLAS_UNICODE_VERSION.to_owned(),
        created_at_unix,
        namespaces: ns_metas,
        blobs: manifest_blobs,
        changed_in_gen: None,
    };
    manifest.validate()?;
    let manifest_bytes =
        serde_json::to_vec_pretty(&manifest).map_err(|e| CompilerError::Json(e.to_string()))?;
    Manifest::from_json_bytes(&manifest_bytes)?;

    // Write transitive blob hash ledger `v1/{gen}/gen_blobs.txt`.
    let blobs = blob_store.sorted_hashes();
    let mut ledger_text = String::with_capacity(blobs.len() * 65);
    for h in &blobs {
        ledger_text.push_str(h);
        ledger_text.push('\n');
    }
    write_atomic(&gen_dir.join("gen_blobs.txt"), ledger_text.as_bytes())?;

    // Write the code-only links refused and still to be read, for people.
    if needs.crosswalk_rel {
        write_code_link_lists(&gen_dir, &lookups, &derived_links)?;
    }

    // Write `v1/{gen}/atlas_credits_telemetry.json` when `albums` was compiled.
    if let Some(ref ct) = credits_telemetry {
        let ct_bytes =
            serde_json::to_vec_pretty(ct).map_err(|e| CompilerError::Json(e.to_string()))?;
        write_atomic(&gen_dir.join("atlas_credits_telemetry.json"), &ct_bytes)?;
    }

    // Evaluate headroom census gate and atomically write `v1/{gen}/census.json`
    // BEFORE activating `v1/{gen}/manifest.json`.
    let (gate_ok, violations) = match total_census.check_headroom_gate() {
        Ok(()) => (true, Vec::new()),
        Err(AtlasFormatError::CensusGateFailed(v)) => (false, v),
        Err(other) => return Err(CompilerError::Format(other)),
    };
    update_rss(&mut peak_rss_kb);

    let report = BuildCensusReport {
        generation_id: cfg.generation.clone(),
        created_at_unix,
        corpus_census: total_census,
        max_discography_untruncated,
        truncated_discography_lists,
        filtered_overlong_urls: url_filter_counts.filtered_overlong_urls,
        filtered_disallowed_urls: url_filter_counts.filtered_disallowed_urls,
        input_lockfile,
        headroom_gate_passed: gate_ok,
        headroom_violations: violations.clone(),
        namespaces: ns_stats,
        dur_ds_telemetry,
        stage_timings_secs: stage_timings,
        total_elapsed_secs: t_total.elapsed().as_secs_f64(),
        peak_rss_kb,
        total_blobs: blobs.len(),
    };
    let census_bytes =
        serde_json::to_vec_pretty(&report).map_err(|e| CompilerError::Json(e.to_string()))?;
    write_atomic(&gen_dir.join("census.json"), &census_bytes)?;

    if !gate_ok {
        if cfg.allow_census_fail {
            return Ok(report);
        }
        return Err(CompilerError::CensusGateFailed(violations));
    }

    // Activate generation only after the census gate passes.
    write_atomic(&gen_dir.join("manifest.json"), &manifest_bytes)?;

    Ok(report)
}

fn namespaces_use_pg(namespaces: &[NamespaceId]) -> bool {
    namespaces.iter().any(|ns| {
        !matches!(
            ns,
            NamespaceId::IdCdStubs | NamespaceId::Layer2AcousticBrainz | NamespaceId::Layer3Wiki
        )
    })
}

fn record_pg_provenance(
    pg: &PgClient,
    lockfile: &mut BTreeMap<String, String>,
) -> Result<(), CompilerError> {
    pg.stream_copy(
        "pg_provenance",
        "SELECT \
           COALESCE((SELECT max(last_updated)::text FROM mb.release_group), ''), \
           COALESCE((SELECT max(last_updated)::text FROM mb.artist), ''), \
           (SELECT count(*)::text FROM discogs.master), \
           (SELECT count(*)::text FROM crosswalk.release_group_mb_discogs WHERE in_dump)",
        |row| {
            lockfile.insert(
                "pg_mirror.mb_release_group_max_updated".into(),
                row.str_or_empty(0).to_owned(),
            );
            lockfile.insert(
                "pg_mirror.mb_artist_max_updated".into(),
                row.str_or_empty(1).to_owned(),
            );
            lockfile.insert(
                "pg_mirror.discogs_master_count".into(),
                row.str_or_empty(2).to_owned(),
            );
            lockfile.insert(
                "pg_mirror.crosswalk_rg_in_dump_count".into(),
                row.str_or_empty(3).to_owned(),
            );
            Ok(())
        },
    )?;
    Ok(())
}

/// Write `refused_code_links.tsv` and `code_links_to_read.tsv` into `dir`.
fn write_code_link_lists(
    dir: &Path,
    lookups: &SharedLookups,
    derived_links: &DerivedLinksMap,
) -> Result<(), CompilerError> {
    let refused = lookups.refused_code_links.to_tsv();
    write_atomic(&dir.join("refused_code_links.tsv"), refused.as_bytes())?;
    let to_read = lookups.code_links_to_read(derived_links);
    write_atomic(&dir.join("code_links_to_read.tsv"), to_read.as_bytes())?;
    let by_steps = StepLink::to_tsv(&derived_links.step_links);
    write_atomic(&dir.join("new_links.tsv"), by_steps.as_bytes())
}

/// Only the album links: what a compile without `--link-overrides` would refuse,
/// and what is still to be read.
pub fn run_code_links(
    psql_cmd: &str,
    verdicts: Option<&Path>,
    out_dir: &Path,
) -> Result<CrosswalkMnTelemetry, CompilerError> {
    let folder = verdicts.and_then(|path| path.canonicalize().ok()?.parent().map(Path::to_owned));
    if folder.is_some() && folder == out_dir.canonicalize().ok() {
        let why = "code-links would write over its input: give another --out-dir";
        return Err(CompilerError::InvalidArgs(why.to_owned()));
    }
    let verdicts = match verdicts {
        Some(path) => CodeLinkVerdicts::load_file(path)?,
        None => CodeLinkVerdicts::default(),
    };
    let pg = PgClient::new(psql_cmd);
    let needs = LookupNeeds::for_namespaces(&[NamespaceId::Redirects]);
    let lookups = SharedLookups::load(&pg, needs, None, &verdicts)?;
    fs::create_dir_all(out_dir).map_err(|e| CompilerError::io(out_dir.display().to_string(), e))?;
    // The linker empties its work folder, so it gets one that no one else uses.
    let work_dir = out_dir.join(format!("work-{}", std::process::id()));
    fs::create_dir(&work_dir).map_err(|e| CompilerError::io(work_dir.display().to_string(), e))?;
    let derived = compute_derived_links(
        &pg,
        &lookups,
        &LinkOverrides::default(),
        LEFT_OUT,
        &work_dir,
    );
    let _ = fs::remove_dir(&work_dir);
    write_code_link_lists(out_dir, &lookups, &derived?)?;
    let LiveVerdicts { file, unplaced, .. } = &lookups.verdicts;
    write_atomic(&out_dir.join("verdicts.tsv"), file.as_bytes())?;
    write_atomic(&out_dir.join("verdicts_unplaced.tsv"), unplaced.as_bytes())?;
    Ok(lookups.crosswalk_mn)
}

/// Compute deterministic SHA-256 digests (`input_lockfile`) for every local
/// input file or input directory configured on the CLI.
pub fn compute_input_lockfile(
    cfg: &CompileConfig,
) -> Result<BTreeMap<String, String>, CompilerError> {
    let mut lockfile = BTreeMap::new();
    let single_files: [(&str, Option<&Path>); 7] = [
        ("discogs_artists_xml", cfg.discogs_artists_xml.as_deref()),
        ("discogs_releases_xml", cfg.discogs_releases_xml.as_deref()),
        ("link_overrides", cfg.link_overrides.as_deref()),
        ("code_link_verdicts", cfg.code_link_verdicts.as_deref()),
        ("wikidata_tsv", cfg.wikidata_tsv.as_deref()),
        ("muziekweb_nt", cfg.muziekweb_nt.as_deref()),
        ("acousticbrainz_rows", cfg.acousticbrainz_rows.as_deref()),
    ];
    for (label, path_opt) in single_files {
        if let Some(path) = path_opt {
            lockfile.insert(label.to_owned(), sha256_file(path)?);
        }
    }
    let dir_inputs: [(&str, Option<&Path>); 2] = [
        ("mb_parquet_dir", cfg.mb_parquet_dir.as_deref()),
        ("id_inputs_dir", cfg.id_inputs_dir.as_deref()),
    ];
    for (label, dir_opt) in dir_inputs {
        if let Some(dir) = dir_opt {
            hash_input_dir(label, dir, dir, &mut lockfile)?;
        }
    }
    Ok(lockfile)
}

fn hash_input_dir(
    label: &str,
    root: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, String>,
) -> Result<(), CompilerError> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| CompilerError::io(dir.display().to_string(), e))?
        .map(|res| {
            res.map(|e| e.path())
                .map_err(|e| CompilerError::io(dir.display().to_string(), e))
        })
        .collect::<Result<Vec<_>, _>>()?;
    entries.sort();

    for path in entries {
        if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && name.starts_with('.')
        {
            continue;
        }
        if path.is_dir() {
            hash_input_dir(label, root, &path, out)?;
        } else if path.is_file() {
            let rel = path.strip_prefix(root).unwrap_or(&path);
            let rel_posix = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            let key = format!("{label}/{rel_posix}");
            out.insert(key, sha256_file(&path)?);
        }
    }
    Ok(())
}

fn validate_required_inputs<F>(cfg: &CompileConfig, has: &F) -> Result<(), CompilerError>
where
    F: Fn(NamespaceId) -> bool,
{
    if has(NamespaceId::AlbumExtra) {
        return Err(CompilerError::InvalidArgs(
            "namespace 'album_extra' is reserved/deprecated and cannot be compiled".into(),
        ));
    }
    if has(NamespaceId::People) && !has(NamespaceId::Albums) {
        return Err(CompilerError::InvalidArgs(
            "compiling 'people' requires 'albums' so credits are inverted from the authoritative \
             album credit builder"
                .into(),
        ));
    }
    if (has(NamespaceId::GidRedirects) || has(NamespaceId::IdDiscId) || has(NamespaceId::IdCdStubs))
        && cfg.id_inputs_dir.is_none()
    {
        return Err(CompilerError::InvalidArgs(
            "--id-inputs-dir is required for gid_redirects, id/discid, or id/cdstubs".into(),
        ));
    }
    if has(NamespaceId::Layer2Muziekweb) && cfg.muziekweb_nt.is_none() {
        return Err(CompilerError::InvalidArgs(
            "--muziekweb-nt is required for layer2/muziekweb".into(),
        ));
    }
    if has(NamespaceId::Layer2AcousticBrainz) && cfg.acousticbrainz_rows.is_none() {
        return Err(CompilerError::InvalidArgs(
            "--acousticbrainz-rows is required for layer2/acousticbrainz".into(),
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn record_ns(
    ns: NamespaceId,
    meta: NamespaceMeta,
    stats: NamespaceStats,
    census: CorpusCensus,
    started_at: Instant,
    ns_metas: &mut BTreeMap<String, NamespaceMeta>,
    ns_stats: &mut BTreeMap<String, NamespaceStats>,
    total_census: &mut CorpusCensus,
    stage_timings: &mut BTreeMap<String, f64>,
) {
    let key_id = ns.as_u16().to_string();
    let path = ns.path().to_owned();
    let elapsed = started_at.elapsed().as_secs_f64();
    eprintln!(
        "[atlas-compiler] {path}: records={} shards={} wire={:.2} MB \
         overflow={:.2} MB ({elapsed:.1}s, rss={} MiB)",
        stats.record_count,
        stats.n_shards,
        stats.total_wire_bytes as f64 / 1e6,
        stats.overflow_wire_bytes as f64 / 1e6,
        read_current_rss_kb().unwrap_or(0) / 1024,
    );
    ns_metas.insert(key_id, meta);
    ns_stats.insert(path.clone(), stats);
    total_census.merge(&census);
    stage_timings.insert(path, elapsed);
}

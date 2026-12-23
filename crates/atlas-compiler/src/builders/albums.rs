use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use atlas_credits::display_dedup::is_mbid;
use atlas_credits::people_dc::derive_people_dc;
use atlas_credits::{
    BuildOptions, DiscogsCreditRow, DiscogsPart, DiscogsReleaseRow, DiscogsSelector,
    DiscogsTrackRow, MbCreditNameRow, MbGroupRow, MbPart, MbPerformanceRow, MbRecordingRelRow,
    MbReleaseRelRow, MbReleaseRow, MbTrackRow, MbWorkRelRow, SourceTables,
    build_discogs_part_with_links, build_mb_part,
};
use atlas_format::caps::{CorpusCensus, MAX_TRACKS_EMIT, MAX_URLS_EMIT};
use atlas_format::dur_ds::{format_uuid_bytes, ms_to_ds, parse_uuid_bytes};
use atlas_format::manifest::NamespaceMeta;
use atlas_format::records::{
    AlbumRecord, ArtistCreditEntry, DerivedLink, MbExtraData, MbLineageEntry, MbPlaceEntry,
    MbSeriesEntry, StudioCompanyEntry, TrackEntry, UrlEntry,
};
use atlas_format::registry::{NamespaceId, shard_id};
use atlas_format::sentinels::{is_special_purpose_discogs_artist, is_special_purpose_mb_artist};

use crate::builders::credits_telemetry::{
    AlbumStratum, AtlasCreditsTelemetry, ShardSampleBuffers, encode_separate_vs_shared_p_pair,
    encode_two_cluster_fallback,
};
use crate::builders::derived_links::DerivedLinksMap;
use crate::builders::people::{push_person_dc, push_person_dg, push_person_mc_role};
use crate::census::{NamespaceStats, observe_album_census};
use crate::discogs_xml::{ParsedDiscogsRelease, stream_discogs_releases_xml};
use crate::error::CompilerError;
use crate::frag_io::{
    BucketFragSink, get_i32, get_str, get_u8, get_u32, put_i32, put_str, put_u8, put_u32,
    read_bucket_frags,
};
use crate::helpers::{
    UrlFilterCounts, classify_mb_rel_url_detailed, classify_mb_rg_url_detailed,
    is_eligible_standalone_release, parse_year_prefix, slugify_link_kind, strip_discogs_disambig,
    url_category_priority,
};
use crate::link_log::{LinkLog, LinkUse};
use crate::lookups::SharedLookups;
use crate::parquet_io::{
    for_each_parquet_row, parquet_has_table, resolve_parquet_files, row_opt_i32, row_opt_string,
};
use crate::pg::{PgClient, parse_pg_text_array, parse_pg_u32_array};
use crate::set_credits::{SetLink, filled_classes, keep_set_credits, load_set_links};
use crate::shard_writer::{
    BlobStore, StreamingShardFinalizer, collect_samples_from_shards, super_bucket_count,
    train_namespace_dict,
};

// Album fragment tags written into the 64 disk super-buckets.
pub const TAG_MB_HEADER: u8 = 1;
pub const TAG_MB_AC: u8 = 2;
pub const TAG_MB_SEC_TYPE: u8 = 3;
pub const TAG_MB_GENRE: u8 = 4;
pub const TAG_TRACK: u8 = 5;
pub const TAG_MB_URL: u8 = 7;
pub const TAG_MB_PLACE: u8 = 8;
pub const TAG_MB_SERIES: u8 = 9;
pub const TAG_MB_ISWC: u8 = 10;
pub const TAG_MB_LINEAGE: u8 = 11;
pub const TAG_DC_MASTER_META: u8 = 12;
pub const TAG_DC_STANDALONE_HDR: u8 = 13;
pub const TAG_DC_STUDIO: u8 = 15;

// MbPart source-table fragment tags.
pub const TAG_MB_PART_REL: u8 = 20;
pub const TAG_MB_PART_ACN: u8 = 21;
pub const TAG_MB_PART_TRACK: u8 = 22;
pub const TAG_MB_PART_REL_REL: u8 = 23;
pub const TAG_MB_PART_REC_REL: u8 = 24;
pub const TAG_MB_PART_PERF: u8 = 25;
pub const TAG_MB_PART_WORK_REL: u8 = 26;

// DiscogsPart source-table + provenance fragment tags.
pub const TAG_DC_PART_RELEASE: u8 = 30;
pub const TAG_DC_PART_TRACK: u8 = 31;
pub const TAG_DC_PART_CREDIT: u8 = 32;
pub const TAG_DC_DERIVED_LINK: u8 = 33;
pub const TAG_DC_MULTI_RG_EXTRA: u8 = 34;
pub const TAG_DC_LONE_LINKED_REL: u8 = 35;
pub const TAG_DC_SET_REL: u8 = 36;

/// Outputs returned by compiling `albums` (`0x0001`), co-produced inverted
/// `people` fragments, and full-planet credit-part telemetry.
#[derive(Debug)]
pub struct AlbumsBuildOutput {
    pub albums: (NamespaceMeta, NamespaceStats, CorpusCensus),
    pub people_frags_dir: Option<PathBuf>,
    pub credited_dc_artists: HashSet<u32>,
    pub emitted_standalone_rids: HashSet<u32>,
    pub url_filter_counts: UrlFilterCounts,
    pub credits_telemetry: AtlasCreditsTelemetry,
}

type RawTrack = (u32, u32, String, Option<u32>, Option<String>);

#[derive(Debug, Default)]
struct AlbumAcc {
    kind: String,
    rg_id: i32,
    rg_ac_id: i32,
    title: String,
    year: Option<i32>,
    pt: Option<String>,
    st: BTreeSet<String>,
    ac: Vec<(u32, String, String)>,
    dc_m: Option<u32>,
    mb_r: Option<String>,
    qid: Option<u32>,
    tracks: Vec<RawTrack>,
    // url_kind -> (rg_level_urls, rel_level_urls)
    urls_by_kind: BTreeMap<String, (BTreeSet<String>, BTreeSet<String>)>,
    genres: BTreeSet<String>,
    styles: BTreeSet<String>,
    st_co: BTreeSet<(String, String, Option<u32>)>,
    places: BTreeSet<(String, String, Option<String>)>,
    series: BTreeSet<(String, String)>,
    iswc: BTreeSet<String>,
    lineage: BTreeSet<(String, String)>,
    // Derived-link & M:N provenance.
    derived_link: Option<DerivedLink>,
    is_extra_multi_rg_copy: bool,
    // MusicBrainz source rows for this RG.
    mb_releases: Vec<MbReleaseRow>,
    mb_credit_names: BTreeSet<(i32, String)>,
    mb_part_tracks: Vec<MbTrackRow>,
    mb_release_rels: Vec<MbReleaseRelRow>,
    mb_recording_rels: Vec<MbRecordingRelRow>,
    mb_performances: Vec<MbPerformanceRow>,
    mb_work_rels: Vec<MbWorkRelRow>,
    // Discogs source rows for this album's selector.
    dc_standalone_rid: Option<u32>,
    dc_linked_lone_rids: BTreeSet<u32>,
    /// Releases of sets and, if `true`, volumes (`set_credits`).
    dc_set_rids: BTreeMap<String, bool>,
    dc_part_releases: Vec<DiscogsReleaseRow>,
    dc_part_tracks: Vec<DiscogsTrackRow>,
    dc_part_credits: Vec<DiscogsCreditRow>,
}

/// Compile `albums` (`0x0001`, 131,072 shards, 64 disk super-buckets) with
/// full `mb_p`/`dc_p` credit parts, derived links, M:N embedding,
/// planet sizing telemetry, and co-produced inverted `people` fragments.
#[allow(clippy::too_many_arguments)]
pub fn build_albums(
    pg: &PgClient,
    lookups: &SharedLookups,
    derived_links: &DerivedLinksMap,
    mb_parquet_dir: Option<&Path>,
    discogs_releases_xml: Option<&Path>,
    link_log: LinkLog,
    emit_people_frags: bool,
    out_dir: &Path,
    work_dir: &Path,
    gen_id: &str,
    zstd_level: i32,
    blob_store: &BlobStore,
) -> Result<AlbumsBuildOutput, CompilerError> {
    build_albums_with_shards(
        pg,
        lookups,
        derived_links,
        mb_parquet_dir,
        discogs_releases_xml,
        link_log,
        emit_people_frags,
        out_dir,
        work_dir,
        gen_id,
        zstd_level,
        blob_store,
        NamespaceId::Albums.spec().default_n_shards,
        NamespaceId::People.spec().default_n_shards,
    )
}

/// Compile `albums` with explicit power-of-two shard counts for `albums` and
/// co-produced `people` fragments (used by production defaults and fast tests).
#[allow(clippy::too_many_arguments)]
pub fn build_albums_with_shards(
    pg: &PgClient,
    lookups: &SharedLookups,
    derived_links: &DerivedLinksMap,
    mb_parquet_dir: Option<&Path>,
    discogs_releases_xml: Option<&Path>,
    mut link_log: LinkLog,
    emit_people_frags: bool,
    out_dir: &Path,
    work_dir: &Path,
    gen_id: &str,
    zstd_level: i32,
    blob_store: &BlobStore,
    n_shards: u32,
    people_n_shards: u32,
) -> Result<AlbumsBuildOutput, CompilerError> {
    let t0 = Instant::now();
    if !n_shards.is_power_of_two() || n_shards == 0 {
        return Err(CompilerError::InvalidArgs(format!(
            "albums n_shards must be a power of two, got {n_shards}"
        )));
    }
    if !people_n_shards.is_power_of_two() || people_n_shards == 0 {
        return Err(CompilerError::InvalidArgs(format!(
            "people n_shards must be a power of two, got {people_n_shards}"
        )));
    }
    let depth = n_shards.trailing_zeros() as u8;
    let n_buckets = super_bucket_count(n_shards).min(n_shards as usize);
    let shards_per_bucket = n_shards / (n_buckets as u32);

    let frag_dir = work_dir.join("albums_frags");
    let mut sink = BucketFragSink::create(frag_dir.clone(), n_shards, n_buckets)?;
    let mut buf = Vec::with_capacity(512);

    let mut telemetry = AtlasCreditsTelemetry::new(gen_id);
    telemetry.derived_links = derived_links.summary.clone();
    telemetry.crosswalk_mn = lookups.crosswalk_mn.clone();

    // Emit derived-link provenance tags and multi-RG extra markers up front.
    for (mb_key, dl) in &derived_links.mb_to_link {
        buf.clear();
        put_str(&mut buf, &dl.tier);
        put_str(&mut buf, &dl.dc_id);
        sink.push(mb_key, TAG_DC_DERIVED_LINK, &buf)?;
    }
    for rgs in lookups.dc_master_to_rg_gids.values() {
        if rgs.len() > 1 {
            for rg_b in &rgs[1..] {
                let key = format!("m:{}", format_uuid_bytes(rg_b));
                sink.push(&key, TAG_DC_MULTI_RG_EXTRA, &[])?;
            }
        }
    }

    // 1. Load flat sorted `artist_credit -> artist_gid` (~70 MB) for MB group acts (`a`).
    let mut ac_artist_gids: Vec<(i32, [u8; 16])> = Vec::new();
    pg.stream_copy(
        "albums.mb_acn_all",
        "SELECT acn.artist_credit, a.gid::text \
         FROM mb.artist_credit_name acn \
         JOIN mb.artist a ON a.id = acn.artist",
        |row| {
            let ac_id = row.req_i32(0, "mb_acn")?;
            let agid_s = row.req_str(1, "mb_acn")?.to_ascii_lowercase();
            if let Ok(agid_b) = parse_uuid_bytes(&agid_s) {
                ac_artist_gids.push((ac_id, agid_b));
            }
            Ok(())
        },
    )?;
    ac_artist_gids.sort_unstable();
    ac_artist_gids.dedup();

    // 2. Stream MB release groups + meta + canonical representative release.
    let mut rep_rel_to_rg: HashMap<i32, i32> = HashMap::new();
    pg.stream_copy(
        "albums.mb_rgs",
        "WITH rep AS ( \
           SELECT DISTINCT ON (r.release_group) r.release_group AS rg_id, r.id AS rel_id, \
                  r.gid::text AS rel_gid \
           FROM mb.release r \
           ORDER BY r.release_group, r.status NULLS LAST, r.id \
         ) \
         SELECT rg.id, rg.gid::text, rg.name, COALESCE(rg.type, 0), \
                COALESCE(rg.artist_credit, 0), \
                COALESCE(rgm.first_release_date_year, 0), \
                COALESCE(rep.rel_id, 0), COALESCE(rep.rel_gid, '') \
         FROM mb.release_group rg \
         LEFT JOIN mb.release_group_meta rgm ON rgm.id = rg.id \
         LEFT JOIN rep ON rep.rg_id = rg.id",
        |row| {
            let rg_id = row.req_i32(0, "mb_rg")?;
            let rg_gid = row.req_str(1, "mb_rg")?.to_ascii_lowercase();
            let title = row.str_or_empty(2);
            let pt_id = row.opt_i32(3).unwrap_or(0);
            let ac_id = row.opt_i32(4).unwrap_or(0);
            let year = row.opt_i32(5).unwrap_or(0);
            let rep_rel_id = row.opt_i32(6).unwrap_or(0);
            let rep_rel_gid = row.str_or_empty(7).to_ascii_lowercase();
            if rep_rel_id > 0 {
                rep_rel_to_rg.insert(rep_rel_id, rg_id);
            }
            let pt = lookups
                .rg_primary_types
                .get(&pt_id)
                .map(String::as_str)
                .unwrap_or("");
            let dc_m = lookups
                .mb_rg_id_to_dc_master
                .get(&rg_id)
                .copied()
                .unwrap_or(0);
            let key = format!("m:{rg_gid}");
            buf.clear();
            put_i32(&mut buf, rg_id);
            put_i32(&mut buf, ac_id);
            put_str(&mut buf, title);
            put_i32(&mut buf, year);
            put_str(&mut buf, pt);
            put_u32(&mut buf, dc_m);
            put_str(&mut buf, &rep_rel_gid);
            sink.push(&key, TAG_MB_HEADER, &buf)?;

            if ac_id > 0 {
                emit_acn_frags(&ac_artist_gids, ac_id, &key, &mut sink, &mut buf)?;
            }
            Ok(())
        },
    )?;

    // 3. Stream ALL MB releases per RG (for `MbPart` + release artist-credit group acts).
    pg.stream_copy(
        "albums.mb_all_releases",
        "SELECT id, gid::text, release_group, COALESCE(artist_credit, 0) FROM mb.release",
        |row| {
            let rel_id = row.req_i32(0, "mb_rel")?;
            let rel_gid = row.req_str(1, "mb_rel")?.to_ascii_lowercase();
            let rg_id = row.req_i32(2, "mb_rel")?;
            let ac_id = row.opt_i32(3).unwrap_or(0);
            let Some(rg_b) = lookups.mb_rg_id_to_gid.get(&rg_id) else {
                return Ok(());
            };
            let key = format!("m:{}", format_uuid_bytes(rg_b));
            buf.clear();
            put_i32(&mut buf, rel_id);
            put_str(&mut buf, &rel_gid);
            put_i32(&mut buf, ac_id);
            sink.push(&key, TAG_MB_PART_REL, &buf)?;

            if ac_id > 0 {
                emit_acn_frags(&ac_artist_gids, ac_id, &key, &mut sink, &mut buf)?;
            }
            Ok(())
        },
    )?;
    drop(ac_artist_gids);

    // 4. MB release-group artist credits (display `AlbumRecord.ac`).
    pg.stream_copy(
        "albums.mb_rg_ac",
        "SELECT rg.gid::text, acn.position, a.gid::text, COALESCE(NULLIF(acn.name, ''), a.name) \
         FROM mb.release_group rg \
         JOIN mb.artist_credit_name acn ON acn.artist_credit = rg.artist_credit \
         JOIN mb.artist a ON a.id = acn.artist",
        |row| {
            let rg_gid = row.req_str(0, "mb_ac")?.to_ascii_lowercase();
            let pos = row.opt_u32(1).unwrap_or(0);
            let a_gid = row.req_str(2, "mb_ac")?.to_ascii_lowercase();
            let name = row.str_or_empty(3);
            let key = format!("m:{rg_gid}");
            let aid_key = format!("a:{a_gid}");
            buf.clear();
            put_u32(&mut buf, pos);
            put_str(&mut buf, &aid_key);
            put_str(&mut buf, name);
            sink.push(&key, TAG_MB_AC, &buf)
        },
    )?;

    // 5. MB secondary types & genre tags.
    pg.stream_copy(
        "albums.mb_sec_types",
        "SELECT rg.gid::text, j.secondary_type \
         FROM mb.release_group_secondary_type_join j \
         JOIN mb.release_group rg ON rg.id = j.release_group",
        |row| {
            let rg_gid = row.req_str(0, "mb_st")?.to_ascii_lowercase();
            let st_id = row.req_i32(1, "mb_st")?;
            if let Some(st_name) = lookups.rg_secondary_types.get(&st_id) {
                let key = format!("m:{rg_gid}");
                buf.clear();
                put_str(&mut buf, st_name);
                sink.push(&key, TAG_MB_SEC_TYPE, &buf)?;
            }
            Ok(())
        },
    )?;

    pg.stream_copy(
        "albums.mb_genres",
        "SELECT rg.gid::text, g.name \
         FROM mb.release_group_tag rgt \
         JOIN mb.release_group rg ON rg.id = rgt.release_group \
         JOIN mb.tag t ON t.id = rgt.tag \
         JOIN mb.genre g ON lower(g.name) = lower(t.name) \
         WHERE rgt.count > 0",
        |row| {
            let rg_gid = row.req_str(0, "mb_genre")?.to_ascii_lowercase();
            let gname = row.str_or_empty(1);
            if !gname.is_empty() {
                let key = format!("m:{rg_gid}");
                buf.clear();
                put_str(&mut buf, gname);
                sink.push(&key, TAG_MB_GENRE, &buf)?;
            }
            Ok(())
        },
    )?;

    // 6. Stream ALL MB tracks (single scan: feeds BOTH canonical `AlbumRecord.tr`
    //    AND all-release `MbPart` tracks, plus compact flat sorted `rec_to_rgs`).
    let mut rec_to_rgs: Vec<(i32, i32)> = Vec::new();
    let mut rep_rec_to_rg_ids: HashMap<i32, Vec<i32>> = HashMap::new();
    let mut rep_rec_id_to_gid: HashMap<i32, [u8; 16]> = HashMap::new();
    let track_parquet_recs = mb_parquet_dir.is_some();

    pg.stream_copy(
        "albums.mb_all_tracks",
        "SELECT m.release, m.position, t.position, t.name, \
                COALESCE(t.length, -1), t.recording, rec.gid::text, t.gid::text \
         FROM mb.track t \
         JOIN mb.medium m ON m.id = t.medium \
         JOIN mb.recording rec ON rec.id = t.recording",
        |row| {
            let rel_id = row.req_i32(0, "mb_tr")?;
            let Some(&rg_id) = lookups.mb_rel_id_to_rg_id.get(&rel_id) else {
                return Ok(());
            };
            let Some(rg_b) = lookups.mb_rg_id_to_gid.get(&rg_id) else {
                return Ok(());
            };
            let med_pos = row.opt_u32(1).unwrap_or(1);
            let tr_pos = row.opt_u32(2).unwrap_or(1);
            let tname = row.str_or_empty(3);
            let len_ms = row.opt_i32(4).unwrap_or(-1);
            let rec_id = row.req_i32(5, "mb_tr")?;
            let rec_gid = row.req_str(6, "mb_tr")?.to_ascii_lowercase();
            let track_gid = row.req_str(7, "mb_tr")?.to_ascii_lowercase();

            rec_to_rgs.push((rec_id, rg_id));
            let key = format!("m:{}", format_uuid_bytes(rg_b));

            // Full `MbPart` track row (all releases of RG).
            buf.clear();
            put_i32(&mut buf, rel_id);
            put_u32(&mut buf, med_pos);
            put_u32(&mut buf, tr_pos);
            put_str(&mut buf, tname);
            put_str(&mut buf, &rec_gid);
            put_str(&mut buf, &track_gid);
            sink.push(&key, TAG_MB_PART_TRACK, &buf)?;

            // Canonical representative tracklist for `AlbumRecord.tr` + parquet extras.
            if rep_rel_to_rg.get(&rel_id) == Some(&rg_id) {
                if track_parquet_recs {
                    rep_rec_to_rg_ids.entry(rec_id).or_default().push(rg_id);
                    if let Ok(b) = parse_uuid_bytes(&rec_gid) {
                        rep_rec_id_to_gid.entry(rec_id).or_insert(b);
                    }
                }
                let ds = if len_ms >= 0 {
                    u32::from(ms_to_ds(len_ms as u64))
                } else {
                    u32::MAX
                };
                buf.clear();
                put_u32(&mut buf, med_pos);
                put_u32(&mut buf, tr_pos);
                put_str(&mut buf, tname);
                put_u32(&mut buf, ds);
                put_str(&mut buf, &rec_gid);
                sink.push(&key, TAG_TRACK, &buf)?;
            }
            Ok(())
        },
    )?;
    rec_to_rgs.sort_unstable();
    rec_to_rgs.dedup();

    // 7. Stream MB relationships for `MbPart` using a single compact flat
    //    `mb.link_attribute` table (~96 MB) with zero correlated SQL.
    stream_mb_part_relations(pg, lookups, &rec_to_rgs, &mut sink, &mut buf)?;
    drop(rec_to_rgs);

    // 8. MB high-value allowlisted URLs (l_release_group_url + l_release_url).
    let mut url_filter_counts = UrlFilterCounts::default();
    stream_mb_album_urls(pg, &mut sink, &mut buf, &mut url_filter_counts)?;

    // 9. 15 CC0 MB Parquet album tables (places, series, iswc, recording lineage).
    if let Some(pdir) = mb_parquet_dir {
        stream_mb_parquet_album_extras(
            pg,
            pdir,
            lookups,
            &rep_rel_to_rg,
            &rep_rec_to_rg_ids,
            &rep_rec_id_to_gid,
            &mut sink,
            &mut buf,
        )?;
    }
    drop(rep_rel_to_rg);
    drop(rep_rec_to_rg_ids);
    drop(rep_rec_id_to_gid);

    // 10. Discogs masters metadata (for genres/styles/unlinked master headers + main_rel_id).
    let mut unlinked_master_main_rids: HashMap<u32, u32> = HashMap::new();
    stream_discogs_masters_meta(
        pg,
        lookups,
        derived_links,
        &mut unlinked_master_main_rids,
        &mut link_log,
        &mut sink,
        &mut buf,
    )?;

    // 11. Discogs releases, tracks, credits, and studios directly from XML (primary)
    //     or PostgreSQL fallback when `--discogs-releases-xml` is not supplied.
    let mut emitted_standalone_rids: HashSet<u32> = HashSet::new();
    let lone_stats = if let Some(xml_path) = discogs_releases_xml {
        stream_discogs_releases_from_xml(
            xml_path,
            lookups,
            &load_set_links(pg, &lookups.verdicts, derived_links)?,
            derived_links,
            &unlinked_master_main_rids,
            &mut emitted_standalone_rids,
            &mut link_log,
            &mut sink,
            &mut buf,
        )?
    } else {
        stream_discogs_releases_from_pg(
            pg,
            lookups,
            derived_links,
            &unlinked_master_main_rids,
            &mut emitted_standalone_rids,
            &mut sink,
            &mut buf,
        )?
    };
    drop(unlinked_master_main_rids);
    telemetry.crosswalk_mn.lone_releases_linked_to_rg = lone_stats.0;
    telemetry.crosswalk_mn.lone_release_routed_rgs = lone_stats.1;

    link_log.finish()?;
    sink.finish()?;

    // Prepare finalizer for `albums` and optional `people_frags`.
    let albums_work = work_dir.join("ns_1_albums");
    if albums_work.exists() {
        fs::remove_dir_all(&albums_work)
            .map_err(|e| CompilerError::io(albums_work.display().to_string(), e))?;
    }
    fs::create_dir_all(&albums_work)
        .map_err(|e| CompilerError::io(albums_work.display().to_string(), e))?;

    let mut albums_fin = StreamingShardFinalizer::new(
        NamespaceId::Albums,
        n_shards,
        depth,
        n_buckets,
        shards_per_bucket,
        albums_work,
        zstd_level,
        None,
        None,
        CorpusCensus::default(),
    );

    let people_frags_dir = work_dir.join("people_frags");
    let mut people_sink = if emit_people_frags {
        Some(BucketFragSink::create(
            people_frags_dir.clone(),
            people_n_shards,
            super_bucket_count(people_n_shards).min(people_n_shards as usize),
        )?)
    } else {
        None
    };
    let mut credited_dc_artists: HashSet<u32> = HashSet::new();

    // Assemble each of the 64 album buckets sequentially in bounded RAM.
    for b in 0..n_buckets {
        let bucket_path = frag_dir.join(format!("b{b:03}.bin"));
        let base_sid = (b as u32) * shards_per_bucket;
        let mut by_shard: Vec<HashMap<String, AlbumAcc>> =
            (0..shards_per_bucket).map(|_| HashMap::new()).collect();

        read_bucket_frags(&bucket_path, |sid, key, tag, payload| {
            let local = sid.saturating_sub(base_sid) as usize;
            if local >= by_shard.len() {
                return Ok(());
            }
            let acc = by_shard[local].entry(key.to_owned()).or_default();
            apply_album_frag(acc, tag, payload);
            Ok(())
        })?;
        let _ = fs::remove_file(&bucket_path);

        let mut bucket_census = CorpusCensus::default();
        let mut shards_out: Vec<Vec<(Vec<u8>, Vec<u8>)>> =
            Vec::with_capacity(shards_per_bucket as usize);

        for (local_idx, shard_map) in by_shard.into_iter().enumerate() {
            let sid = base_sid + local_idx as u32;
            let sample_16 = sid.is_multiple_of(16);
            let sample_32 = sid.is_multiple_of(32);
            let mut sample_bufs = if sample_16 || sample_32 {
                Some(ShardSampleBuffers::default())
            } else {
                None
            };

            let mut sorted_shard: Vec<(String, AlbumAcc)> = shard_map.into_iter().collect();
            sorted_shard.sort_by(|a, b| a.0.cmp(&b.0));

            let mut recs = Vec::with_capacity(sorted_shard.len());
            for (key, acc) in sorted_shard {
                if acc.kind.is_empty() {
                    continue;
                }
                let is_extra_multi_rg = acc.is_extra_multi_rg_copy;
                let fin_out = finalize_album_acc(&key, acc, lookups, sample_16)?;
                let album = fin_out.album;

                if album.k == "mb" && album.dc_p.is_some() {
                    if let Some(mid) = album.dc_m
                        && lookups
                            .dc_master_to_rg_gids
                            .get(&mid)
                            .is_some_and(|v| v.len() > 1)
                    {
                        telemetry.crosswalk_mn.mn_emitted_rgs += 1;
                    }
                    if fin_out.used_lone_selector && album.dl.is_none() {
                        telemetry.crosswalk_mn.lone_release_emitted_rgs += 1;
                    }
                }

                if album.dl.is_some() {
                    telemetry
                        .derived_links
                        .record_studio_gain(album.mb_p.as_ref(), album.dc_p.as_ref());
                }

                // Track `people.dc` rule counts + invert people fragments.
                if let Some(ref dc_p) = album.dc_p {
                    // A record that only Discogs has needs two editions, or most shards of
                    // `people` would change every month.
                    let in_mb = album.k == "mb";
                    let with_ma = derive_people_dc(dc_p, true, in_mb);
                    let studio = with_ma.iter().filter(|(_, c)| c.is_studio()).count();
                    if studio > 0 {
                        telemetry.people_dc_rule.albums_emitting_studio_only += 1;
                        telemetry.people_dc_rule.entries_studio_only += studio as u64;
                    }
                    if !with_ma.is_empty() {
                        telemetry
                            .people_dc_rule
                            .albums_emitting_with_mastering_and_artwork += 1;
                        telemetry.people_dc_rule.entries_with_mastering_and_artwork +=
                            with_ma.len() as u64;
                    }
                    if let Some(ref mut psink) = people_sink {
                        emit_inverted_people_frags_dc(
                            &key,
                            &album,
                            &with_ma,
                            psink,
                            &mut credited_dc_artists,
                        )?;
                    }
                }
                if let Some(ref mut psink) = people_sink {
                    emit_inverted_people_frags_ac_and_mb(
                        &key,
                        &album,
                        psink,
                        &mut credited_dc_artists,
                    )?;
                }

                observe_album_census(
                    &mut bucket_census,
                    &album,
                    fin_out.tr_trunc,
                    fin_out.urls_trunc,
                );
                let body =
                    serde_json::to_vec(&album).map_err(|e| CompilerError::Json(e.to_string()))?;

                let stratum = classify_stratum(&album);
                telemetry.observe_album(stratum, &album, body.len(), is_extra_multi_rg)?;

                if let Some(ref mut sbufs) = sample_bufs {
                    if sample_16 {
                        *sbufs.albums_by_stratum.entry(stratum).or_insert(0) += 1;
                        sbufs
                            .detail_by_stratum
                            .entry(stratum)
                            .or_default()
                            .extend_from_slice(&body);

                        let base_body = if let Some(ref base) = fin_out.base_album {
                            serde_json::to_vec(base)
                                .map_err(|e| CompilerError::Json(e.to_string()))?
                        } else {
                            body.clone()
                        };
                        sbufs
                            .base_by_stratum
                            .entry(stratum)
                            .or_default()
                            .extend_from_slice(&base_body);

                        if let (Some(mb_p), Some(dc_p)) = (&album.mb_p, &album.dc_p) {
                            let (sep, shr) = encode_separate_vs_shared_p_pair(mb_p, dc_p)?;
                            sbufs.separate_p_buf.extend_from_slice(&sep);
                            sbufs.shared_p_buf.extend_from_slice(&shr);
                            sbufs.both_parts_count += 1;
                        }

                        if is_extra_multi_rg && let Some(ref dc_p) = album.dc_p {
                            let dc_bytes = dc_p
                                .to_compact_json()
                                .map_err(|e| CompilerError::Json(e.to_string()))?;
                            sbufs.dup_dc_p_buf.extend_from_slice(&dc_bytes);
                        }
                    }

                    if sample_32
                        && let Some(ref dc_p) = album.dc_p
                        && album.dc_m.is_some()
                    {
                        let total_eds: u64 = dc_p.e.iter().map(|e| e.2).sum();
                        if total_eds >= 2 {
                            let pe_bytes = dc_p
                                .to_compact_json()
                                .map_err(|e| CompilerError::Json(e.to_string()))?;
                            let tc_bytes = encode_two_cluster_fallback(dc_p)?;
                            sbufs.per_edition_buf.extend_from_slice(&pe_bytes);
                            sbufs.two_cluster_buf.extend_from_slice(&tc_bytes);
                            sbufs.multi_edition_count += 1;
                        }
                    }
                }

                recs.push((key.into_bytes(), body));
            }
            if let Some(sbufs) = sample_bufs {
                sbufs.flush_into(&mut telemetry)?;
            }
            shards_out.push(recs);
        }

        if b == 0 {
            let samples = collect_samples_from_shards(&shards_out);
            let (dict, dict_meta) = train_namespace_dict(&samples, zstd_level, blob_store)?;
            albums_fin.set_dict(dict, dict_meta);
        }
        albums_fin.merge_census(&bucket_census);
        albums_fin.process_bucket(b, shards_out, blob_store)?;
    }
    let _ = fs::remove_dir_all(&frag_dir);

    telemetry.crosswalk_mn.rgs_with_lone_release_selector =
        telemetry.crosswalk_mn.lone_release_emitted_rgs;
    telemetry.finalize_all();
    let albums_res = albums_fin.finish(out_dir, gen_id, t0)?;
    let people_dir_out = match people_sink {
        Some(ps) => Some(ps.finish()?),
        None => None,
    };

    Ok(AlbumsBuildOutput {
        albums: albums_res,
        people_frags_dir: people_dir_out,
        credited_dc_artists,
        emitted_standalone_rids,
        url_filter_counts,
        credits_telemetry: telemetry,
    })
}

fn classify_stratum(album: &AlbumRecord) -> AlbumStratum {
    match album.k.as_str() {
        "mb" => {
            if album.dl.is_some() {
                AlbumStratum::DerivedLinkedMb
            } else if album.dc_m.is_some() || album.dc_p.is_some() {
                AlbumStratum::LinkedMb
            } else {
                AlbumStratum::UnlinkedMb
            }
        }
        "dm" => AlbumStratum::UnlinkedDm,
        _ => AlbumStratum::StandaloneDr,
    }
}

fn emit_acn_frags(
    ac_artist_gids: &[(i32, [u8; 16])],
    ac_id: i32,
    album_key: &str,
    sink: &mut BucketFragSink,
    buf: &mut Vec<u8>,
) -> Result<(), CompilerError> {
    let start = ac_artist_gids.partition_point(|&(id, _)| id < ac_id);
    for &(id, agid_b) in &ac_artist_gids[start..] {
        if id != ac_id {
            break;
        }
        let agid_s = format_uuid_bytes(&agid_b);
        buf.clear();
        put_i32(buf, ac_id);
        put_str(buf, &agid_s);
        sink.push(album_key, TAG_MB_PART_ACN, buf)?;
    }
    Ok(())
}

fn format_link_attrs(
    link_attrs: &[(i32, u32)],
    link_id: i32,
    attr_type_names: &HashMap<u32, String>,
) -> String {
    let start = link_attrs.partition_point(|&(lid, _)| lid < link_id);
    if start >= link_attrs.len() || link_attrs[start].0 != link_id {
        return String::new();
    }
    let mut names: Vec<&str> = Vec::new();
    for &(lid, atid) in &link_attrs[start..] {
        if lid != link_id {
            break;
        }
        if let Some(n) = attr_type_names.get(&atid)
            && !n.is_empty()
        {
            names.push(n.as_str());
        }
    }
    names.sort_unstable();
    names.join("|")
}

fn stream_mb_part_relations(
    pg: &PgClient,
    lookups: &SharedLookups,
    rec_to_rgs: &[(i32, i32)],
    sink: &mut BucketFragSink,
    buf: &mut Vec<u8>,
) -> Result<(), CompilerError> {
    // Load `mb.link_attribute` once (~96 MB flat array) so all 3 relationship
    // scans avoid repeated Postgres `GROUP BY` hash aggregates.
    let mut link_attrs: Vec<(i32, u32)> = Vec::new();
    pg.stream_copy(
        "albums.mb_link_attributes",
        "SELECT link, attribute_type FROM mb.link_attribute",
        |row| {
            let lid = row.req_i32(0, "mb_la")?;
            let atid = row.req_u32(1, "mb_la")?;
            link_attrs.push((lid, atid));
            Ok(())
        },
    )?;
    link_attrs.sort_unstable();

    // 1. `mb.l_artist_release` -> `TAG_MB_PART_REL_REL`.
    pg.stream_copy(
        "albums.mb_part_rel_rels",
        "SELECT lar.entity1, l.id, l.link_type, a.gid::text, a.name, \
                COALESCE(lar.entity0_credit, '') \
         FROM mb.l_artist_release lar \
         JOIN mb.link l ON l.id = lar.link \
         JOIN mb.artist a ON a.id = lar.entity0",
        |row| {
            let rel_id = row.req_i32(0, "mb_rel_rel")?;
            let Some(&rg_id) = lookups.mb_rel_id_to_rg_id.get(&rel_id) else {
                return Ok(());
            };
            let Some(rg_b) = lookups.mb_rg_id_to_gid.get(&rg_id) else {
                return Ok(());
            };
            let link_id = row.req_i32(1, "mb_rel_rel")?;
            let lt_id = row.req_u32(2, "mb_rel_rel")?;
            let Some(rel_type) = lookups.link_type_names.get(&lt_id) else {
                return Ok(());
            };
            let artist_gid = row.req_str(3, "mb_rel_rel")?.to_ascii_lowercase();
            let artist_name = row.str_or_empty(4);
            let credit = row.str_or_empty(5);
            let attrs = format_link_attrs(&link_attrs, link_id, &lookups.attr_type_names);

            let key = format!("m:{}", format_uuid_bytes(rg_b));
            buf.clear();
            put_i32(&mut *buf, rel_id);
            put_str(&mut *buf, rel_type);
            put_str(&mut *buf, &attrs);
            put_str(&mut *buf, &artist_gid);
            put_str(&mut *buf, artist_name);
            put_str(&mut *buf, credit);
            sink.push(&key, TAG_MB_PART_REL_REL, buf)
        },
    )?;

    // 2. `mb.l_artist_recording` -> `TAG_MB_PART_REC_REL` via `rec_to_rgs`.
    pg.stream_copy(
        "albums.mb_part_rec_rels",
        "SELECT lar.entity1, rec.gid::text, l.id, l.link_type, a.gid::text, a.name, \
                COALESCE(lar.entity0_credit, '') \
         FROM mb.l_artist_recording lar \
         JOIN mb.recording rec ON rec.id = lar.entity1 \
         JOIN mb.link l ON l.id = lar.link \
         JOIN mb.artist a ON a.id = lar.entity0",
        |row| {
            let rec_id = row.req_i32(0, "mb_rec_rel")?;
            let start = rec_to_rgs.partition_point(|&(r, _)| r < rec_id);
            if start >= rec_to_rgs.len() || rec_to_rgs[start].0 != rec_id {
                return Ok(());
            }
            let rec_gid = row.req_str(1, "mb_rec_rel")?.to_ascii_lowercase();
            let link_id = row.req_i32(2, "mb_rec_rel")?;
            let lt_id = row.req_u32(3, "mb_rec_rel")?;
            let Some(rel_type) = lookups.link_type_names.get(&lt_id) else {
                return Ok(());
            };
            let artist_gid = row.req_str(4, "mb_rec_rel")?.to_ascii_lowercase();
            let artist_name = row.str_or_empty(5);
            let credit = row.str_or_empty(6);
            let attrs = format_link_attrs(&link_attrs, link_id, &lookups.attr_type_names);

            buf.clear();
            put_str(&mut *buf, &rec_gid);
            put_str(&mut *buf, rel_type);
            put_str(&mut *buf, &attrs);
            put_str(&mut *buf, &artist_gid);
            put_str(&mut *buf, artist_name);
            put_str(&mut *buf, credit);

            for &(r, rg_id) in &rec_to_rgs[start..] {
                if r != rec_id {
                    break;
                }
                if let Some(rg_b) = lookups.mb_rg_id_to_gid.get(&rg_id) {
                    let key = format!("m:{}", format_uuid_bytes(rg_b));
                    sink.push(&key, TAG_MB_PART_REC_REL, buf)?;
                }
            }
            Ok(())
        },
    )?;

    // 3. `mb.l_recording_work` (`performance` only) -> `TAG_MB_PART_PERF` + `work_to_rgs`.
    let mut work_to_rgs: Vec<(i32, i32)> = Vec::new();
    pg.stream_copy(
        "albums.mb_part_performances",
        "SELECT lrw.entity0, rec.gid::text, lrw.entity1 \
         FROM mb.l_recording_work lrw \
         JOIN mb.link l ON l.id = lrw.link \
         JOIN mb.link_type lt ON lt.id = l.link_type \
         JOIN mb.recording rec ON rec.id = lrw.entity0 \
         WHERE lt.name = 'performance'",
        |row| {
            let rec_id = row.req_i32(0, "mb_perf")?;
            let start = rec_to_rgs.partition_point(|&(r, _)| r < rec_id);
            if start >= rec_to_rgs.len() || rec_to_rgs[start].0 != rec_id {
                return Ok(());
            }
            let rec_gid = row.req_str(1, "mb_perf")?.to_ascii_lowercase();
            let work_id = row.req_i32(2, "mb_perf")?;

            buf.clear();
            put_str(&mut *buf, &rec_gid);
            put_i32(&mut *buf, work_id);

            for &(r, rg_id) in &rec_to_rgs[start..] {
                if r != rec_id {
                    break;
                }
                work_to_rgs.push((work_id, rg_id));
                if let Some(rg_b) = lookups.mb_rg_id_to_gid.get(&rg_id) {
                    let key = format!("m:{}", format_uuid_bytes(rg_b));
                    sink.push(&key, TAG_MB_PART_PERF, buf)?;
                }
            }
            Ok(())
        },
    )?;
    work_to_rgs.sort_unstable();
    work_to_rgs.dedup();

    // 4. `mb.l_artist_work` -> `TAG_MB_PART_WORK_REL` via `work_to_rgs`.
    pg.stream_copy(
        "albums.mb_part_work_rels",
        "SELECT law.entity1, l.id, l.link_type, a.gid::text, a.name, \
                COALESCE(law.entity0_credit, '') \
         FROM mb.l_artist_work law \
         JOIN mb.link l ON l.id = law.link \
         JOIN mb.artist a ON a.id = law.entity0",
        |row| {
            let work_id = row.req_i32(0, "mb_work_rel")?;
            let start = work_to_rgs.partition_point(|&(w, _)| w < work_id);
            if start >= work_to_rgs.len() || work_to_rgs[start].0 != work_id {
                return Ok(());
            }
            let link_id = row.req_i32(1, "mb_work_rel")?;
            let lt_id = row.req_u32(2, "mb_work_rel")?;
            let Some(rel_type) = lookups.link_type_names.get(&lt_id) else {
                return Ok(());
            };
            let artist_gid = row.req_str(3, "mb_work_rel")?.to_ascii_lowercase();
            let artist_name = row.str_or_empty(4);
            let credit = row.str_or_empty(5);
            let attrs = format_link_attrs(&link_attrs, link_id, &lookups.attr_type_names);

            buf.clear();
            put_i32(&mut *buf, work_id);
            put_str(&mut *buf, rel_type);
            put_str(&mut *buf, &attrs);
            put_str(&mut *buf, &artist_gid);
            put_str(&mut *buf, artist_name);
            put_str(&mut *buf, credit);

            for &(w, rg_id) in &work_to_rgs[start..] {
                if w != work_id {
                    break;
                }
                if let Some(rg_b) = lookups.mb_rg_id_to_gid.get(&rg_id) {
                    let key = format!("m:{}", format_uuid_bytes(rg_b));
                    sink.push(&key, TAG_MB_PART_WORK_REL, buf)?;
                }
            }
            Ok(())
        },
    )?;

    Ok(())
}

fn stream_mb_album_urls(
    pg: &PgClient,
    sink: &mut BucketFragSink,
    buf: &mut Vec<u8>,
    url_counts: &mut UrlFilterCounts,
) -> Result<(), CompilerError> {
    pg.stream_copy(
        "albums.mb_rg_urls",
        "SELECT rg.gid::text, l.link_type, u.url \
         FROM mb.l_release_group_url lru \
         JOIN mb.release_group rg ON rg.id = lru.entity0 \
         JOIN mb.link l ON l.id = lru.link \
         JOIN mb.url u ON u.id = lru.entity1 \
         WHERE l.link_type IN (90, 353, 284, 287, 89) OR u.url ~* 'bandcamp\\.com'",
        |row| {
            let rg_gid = row.req_str(0, "rg_url")?.to_ascii_lowercase();
            let lt = row.req_u32(1, "rg_url")?;
            let url = row.str_or_empty(2);
            if let Some(kind) = url_counts.record(classify_mb_rg_url_detailed(lt, url)) {
                let key = format!("m:{rg_gid}");
                buf.clear();
                put_u8(&mut *buf, 1);
                put_str(&mut *buf, kind);
                put_str(&mut *buf, url);
                sink.push(&key, TAG_MB_URL, buf)?;
            }
            Ok(())
        },
    )?;

    pg.stream_copy(
        "albums.mb_rel_urls",
        "SELECT rg.gid::text, l.link_type, u.url \
         FROM mb.release r \
         JOIN mb.release_group rg ON rg.id = r.release_group \
         JOIN mb.l_release_url lru ON lru.entity0 = r.id \
         JOIN mb.link l ON l.id = lru.link \
         JOIN mb.url u ON u.id = lru.entity1 \
         WHERE l.link_type IN (755, 76) OR u.url ~* 'bandcamp\\.com|allmusic\\.com'",
        |row| {
            let rg_gid = row.req_str(0, "rel_url")?.to_ascii_lowercase();
            let lt = row.req_u32(1, "rel_url")?;
            let url = row.str_or_empty(2);
            if let Some(kind) = url_counts.record(classify_mb_rel_url_detailed(lt, url)) {
                let key = format!("m:{rg_gid}");
                buf.clear();
                put_u8(&mut *buf, 2);
                put_str(&mut *buf, kind);
                put_str(&mut *buf, url);
                sink.push(&key, TAG_MB_URL, buf)?;
            }
            Ok(())
        },
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn stream_mb_parquet_album_extras(
    pg: &PgClient,
    pdir: &Path,
    lookups: &SharedLookups,
    rep_rel_to_rg: &HashMap<i32, i32>,
    rec_to_rg_ids: &HashMap<i32, Vec<i32>>,
    rec_id_to_gid: &HashMap<i32, [u8; 16]>,
    sink: &mut BucketFragSink,
    buf: &mut Vec<u8>,
) -> Result<(), CompilerError> {
    let mut needed_links: HashSet<i32> = HashSet::new();
    let link_tables = [
        "l_place_release",
        "l_place_recording",
        "l_recording_recording",
        "l_work_work",
    ];
    for tbl in link_tables {
        if parquet_has_table(pdir, tbl) {
            let files = resolve_parquet_files(pdir, tbl)?;
            for_each_parquet_row(&files, &["link"], |row| {
                if let Some(lid) = row_opt_i32(row, 0) {
                    needed_links.insert(lid);
                }
                Ok(())
            })?;
        }
    }

    let mut link_to_lt: HashMap<i32, u32> = HashMap::with_capacity(needed_links.len());
    if !needed_links.is_empty() {
        pg.stream_copy(
            "albums.mb_link_types",
            "SELECT id, link_type FROM mb.link",
            |row| {
                let lid = row.req_i32(0, "mb.link")?;
                if needed_links.contains(&lid) {
                    let lt = row.req_u32(1, "mb.link")?;
                    link_to_lt.insert(lid, lt);
                }
                Ok(())
            },
        )?;
    }

    // 1. Places
    if parquet_has_table(pdir, "place") {
        let place_files = resolve_parquet_files(pdir, "place")?;
        let mut places: HashMap<i32, (String, Option<String>)> = HashMap::new();
        for_each_parquet_row(&place_files, &["id", "name", "area"], |row| {
            if let (Some(pid), Some(name)) = (row_opt_i32(row, 0), row_opt_string(row, 1))
                && !name.is_empty()
            {
                let area = row_opt_i32(row, 2).and_then(|aid| lookups.areas.get(&aid).cloned());
                places.insert(pid, (name, area));
            }
            Ok(())
        })?;

        if parquet_has_table(pdir, "l_place_release") {
            let files = resolve_parquet_files(pdir, "l_place_release")?;
            for_each_parquet_row(&files, &["entity0", "entity1", "link"], |row| {
                if let (Some(pid), Some(rel_id), Some(lid)) = (
                    row_opt_i32(row, 0),
                    row_opt_i32(row, 1),
                    row_opt_i32(row, 2),
                ) && let Some(&rg_id) = rep_rel_to_rg.get(&rel_id)
                    && let Some(rg_b) = lookups.mb_rg_id_to_gid.get(&rg_id)
                    && let Some((pname, area)) = places.get(&pid)
                    && let Some(&lt) = link_to_lt.get(&lid)
                    && let Some(lt_name) = lookups.link_type_names.get(&lt)
                {
                    let kind = slugify_link_kind(lt_name);
                    let key = format!("m:{}", format_uuid_bytes(rg_b));
                    buf.clear();
                    put_str(&mut *buf, &kind);
                    put_str(&mut *buf, pname);
                    put_str(&mut *buf, area.as_deref().unwrap_or(""));
                    sink.push(&key, TAG_MB_PLACE, buf)?;
                }
                Ok(())
            })?;
        }

        if parquet_has_table(pdir, "l_place_recording") {
            let files = resolve_parquet_files(pdir, "l_place_recording")?;
            for_each_parquet_row(&files, &["entity0", "entity1", "link"], |row| {
                if let (Some(pid), Some(rec_id), Some(lid)) = (
                    row_opt_i32(row, 0),
                    row_opt_i32(row, 1),
                    row_opt_i32(row, 2),
                ) && let Some(rg_ids) = rec_to_rg_ids.get(&rec_id)
                    && let Some((pname, area)) = places.get(&pid)
                    && let Some(&lt) = link_to_lt.get(&lid)
                    && let Some(lt_name) = lookups.link_type_names.get(&lt)
                {
                    let kind = slugify_link_kind(lt_name);
                    buf.clear();
                    put_str(&mut *buf, &kind);
                    put_str(&mut *buf, pname);
                    put_str(&mut *buf, area.as_deref().unwrap_or(""));
                    for &rg_id in rg_ids {
                        if let Some(rg_b) = lookups.mb_rg_id_to_gid.get(&rg_id) {
                            let key = format!("m:{}", format_uuid_bytes(rg_b));
                            sink.push(&key, TAG_MB_PLACE, buf)?;
                        }
                    }
                }
                Ok(())
            })?;
        }
    }

    // 2. Series
    if parquet_has_table(pdir, "series") {
        let s_files = resolve_parquet_files(pdir, "series")?;
        let mut series_map: HashMap<i32, (String, String)> = HashMap::new();
        for_each_parquet_row(&s_files, &["id", "gid", "name"], |row| {
            if let (Some(sid), Some(gid), Some(name)) = (
                row_opt_i32(row, 0),
                row_opt_string(row, 1),
                row_opt_string(row, 2),
            ) && !name.is_empty()
            {
                series_map.insert(sid, (format!("s:{}", gid.to_ascii_lowercase()), name));
            }
            Ok(())
        })?;

        if parquet_has_table(pdir, "l_release_group_series") {
            let files = resolve_parquet_files(pdir, "l_release_group_series")?;
            for_each_parquet_row(&files, &["entity0", "entity1"], |row| {
                if let (Some(rg_id), Some(sid)) = (row_opt_i32(row, 0), row_opt_i32(row, 1))
                    && let Some(rg_b) = lookups.mb_rg_id_to_gid.get(&rg_id)
                    && let Some((sgid, sname)) = series_map.get(&sid)
                {
                    let key = format!("m:{}", format_uuid_bytes(rg_b));
                    buf.clear();
                    put_str(&mut *buf, sgid);
                    put_str(&mut *buf, sname);
                    sink.push(&key, TAG_MB_SERIES, buf)?;
                }
                Ok(())
            })?;
        }

        if parquet_has_table(pdir, "l_release_series") {
            let files = resolve_parquet_files(pdir, "l_release_series")?;
            for_each_parquet_row(&files, &["entity0", "entity1"], |row| {
                if let (Some(rel_id), Some(sid)) = (row_opt_i32(row, 0), row_opt_i32(row, 1))
                    && let Some(&rg_id) = rep_rel_to_rg.get(&rel_id)
                    && let Some(rg_b) = lookups.mb_rg_id_to_gid.get(&rg_id)
                    && let Some((sgid, sname)) = series_map.get(&sid)
                {
                    let key = format!("m:{}", format_uuid_bytes(rg_b));
                    buf.clear();
                    put_str(&mut *buf, sgid);
                    put_str(&mut *buf, sname);
                    sink.push(&key, TAG_MB_SERIES, buf)?;
                }
                Ok(())
            })?;
        }
    }

    // 3. ISWC + l_work_work lineage
    let mut work_to_iswcs: HashMap<i32, Vec<String>> = HashMap::new();
    if parquet_has_table(pdir, "iswc") {
        let files = resolve_parquet_files(pdir, "iswc")?;
        for_each_parquet_row(&files, &["work", "iswc"], |row| {
            if let (Some(wid), Some(code)) = (row_opt_i32(row, 0), row_opt_string(row, 1))
                && !code.is_empty()
            {
                work_to_iswcs.entry(wid).or_default().push(code);
            }
            Ok(())
        })?;
    }

    let mut work_edges: HashMap<i32, Vec<(i32, u32)>> = HashMap::new();
    if parquet_has_table(pdir, "l_work_work") {
        let files = resolve_parquet_files(pdir, "l_work_work")?;
        for_each_parquet_row(&files, &["entity0", "entity1", "link"], |row| {
            if let (Some(w0), Some(w1), Some(lid)) = (
                row_opt_i32(row, 0),
                row_opt_i32(row, 1),
                row_opt_i32(row, 2),
            ) && let Some(&lt) = link_to_lt.get(&lid)
                && lookups.link_type_names.contains_key(&lt)
            {
                work_edges.entry(w0).or_default().push((w1, lt));
            }
            Ok(())
        })?;
    }

    let mut work_to_rgs: HashMap<i32, HashSet<i32>> = HashMap::new();
    if !work_to_iswcs.is_empty() || !work_edges.is_empty() {
        pg.stream_copy(
            "albums.mb_rec_work",
            "SELECT entity0, entity1 FROM mb.l_recording_work",
            |row| {
                let rec_id = row.req_i32(0, "lrw")?;
                let work_id = row.req_i32(1, "lrw")?;
                let Some(rg_ids) = rec_to_rg_ids.get(&rec_id) else {
                    return Ok(());
                };
                if let Some(codes) = work_to_iswcs.get(&work_id) {
                    for &rg_id in rg_ids {
                        if let Some(rg_b) = lookups.mb_rg_id_to_gid.get(&rg_id) {
                            let key = format!("m:{}", format_uuid_bytes(rg_b));
                            for code in codes {
                                buf.clear();
                                put_str(&mut *buf, code);
                                sink.push(&key, TAG_MB_ISWC, buf)?;
                            }
                        }
                    }
                }
                if work_edges.contains_key(&work_id) {
                    work_to_rgs
                        .entry(work_id)
                        .or_default()
                        .extend(rg_ids.iter().copied());
                }
                Ok(())
            },
        )?;
    }

    if !work_to_rgs.is_empty() {
        let mut needed_target_works: HashSet<i32> = HashSet::new();
        for w0 in work_to_rgs.keys() {
            if let Some(edges) = work_edges.get(w0) {
                for &(w1, _) in edges {
                    needed_target_works.insert(w1);
                }
            }
        }
        let mut work_id_to_gid: HashMap<i32, [u8; 16]> =
            HashMap::with_capacity(needed_target_works.len());
        if !needed_target_works.is_empty() {
            pg.stream_copy(
                "albums.mb_work_gids",
                "SELECT id, gid::text FROM mb.work",
                |row| {
                    let wid = row.req_i32(0, "mb.work")?;
                    if needed_target_works.contains(&wid) {
                        let gid_s = row.req_str(1, "mb.work")?.to_ascii_lowercase();
                        if let Ok(gid_b) = parse_uuid_bytes(&gid_s) {
                            work_id_to_gid.insert(wid, gid_b);
                        }
                    }
                    Ok(())
                },
            )?;
        }
        for (w0, rg_ids) in work_to_rgs {
            let Some(edges) = work_edges.get(&w0) else {
                continue;
            };
            for &(w1, lt) in edges {
                if let (Some(target_b), Some(lt_name)) =
                    (work_id_to_gid.get(&w1), lookups.link_type_names.get(&lt))
                {
                    let kind = slugify_link_kind(lt_name);
                    let target_ref = format!("w:{}", format_uuid_bytes(target_b));
                    buf.clear();
                    put_str(&mut *buf, &kind);
                    put_str(&mut *buf, &target_ref);
                    for &rg_id in &rg_ids {
                        if let Some(rg_b) = lookups.mb_rg_id_to_gid.get(&rg_id) {
                            let key = format!("m:{}", format_uuid_bytes(rg_b));
                            sink.push(&key, TAG_MB_LINEAGE, buf)?;
                        }
                    }
                }
            }
        }
    }

    // 4. Recording lineage
    if parquet_has_table(pdir, "l_recording_recording") {
        let files = resolve_parquet_files(pdir, "l_recording_recording")?;
        for_each_parquet_row(&files, &["entity0", "entity1", "link"], |row| {
            if let (Some(r0), Some(r1), Some(lid)) = (
                row_opt_i32(row, 0),
                row_opt_i32(row, 1),
                row_opt_i32(row, 2),
            ) && let Some(rg_ids) = rec_to_rg_ids.get(&r0)
                && let Some(target_b) = rec_id_to_gid.get(&r1)
                && let Some(&lt) = link_to_lt.get(&lid)
                && let Some(lt_name) = lookups.link_type_names.get(&lt)
            {
                let kind = slugify_link_kind(lt_name);
                let target_uuid = format_uuid_bytes(target_b);
                buf.clear();
                put_str(&mut *buf, &kind);
                put_str(&mut *buf, &target_uuid);
                for &rg_id in rg_ids {
                    if let Some(rg_b) = lookups.mb_rg_id_to_gid.get(&rg_id) {
                        let key = format!("m:{}", format_uuid_bytes(rg_b));
                        sink.push(&key, TAG_MB_LINEAGE, buf)?;
                    }
                }
            }
            Ok(())
        })?;
    }

    Ok(())
}

fn stream_discogs_masters_meta(
    pg: &PgClient,
    lookups: &SharedLookups,
    derived_links: &DerivedLinksMap,
    unlinked_master_main_rids: &mut HashMap<u32, u32>,
    link_log: &mut LinkLog,
    sink: &mut BucketFragSink,
    buf: &mut Vec<u8>,
) -> Result<(), CompilerError> {
    pg.stream_copy(
        "albums.dc_masters",
        "SELECT m.id, COALESCE(m.main_release_id, 0), COALESCE(m.title, ''), \
                COALESCE(m.year, 0), \
                COALESCE(m.genres::text, '{}'), COALESCE(m.styles::text, '{}'), \
                COALESCE(m.artist_ids::text, '{}'), COALESCE(m.artist_names::text, '{}') \
         FROM discogs.master m \
         ORDER BY m.id",
        |row| {
            let mid = row.req_u32(0, "dc_master")?;
            let main_rel_id = row.opt_u32(1).unwrap_or(0);
            let title = row.str_or_empty(2);
            let year = row.opt_i32(3).unwrap_or(0);
            let genres = parse_pg_text_array(row.str_or_empty(4));
            let styles = parse_pg_text_array(row.str_or_empty(5));
            let aids = parse_pg_u32_array(row.str_or_empty(6));
            let anames = parse_pg_text_array(row.str_or_empty(7));

            let mut target_keys: Vec<(String, bool)> = Vec::new();
            if let Some(rg_list) = lookups.dc_master_to_rg_gids.get(&mid) {
                for rg_b in rg_list {
                    target_keys.push((format!("m:{}", format_uuid_bytes(rg_b)), true));
                }
            } else if let Some(mb_key) = derived_links.dc_master_to_mb_key.get(&mid) {
                target_keys.push((mb_key.clone(), true));
            } else {
                if main_rel_id > 0 {
                    unlinked_master_main_rids.insert(main_rel_id, mid);
                }
                target_keys.push((format!("dm:{mid}"), false));
            }

            for (key, is_linked) in target_keys {
                if is_linked {
                    link_log.write(&key, LinkUse::Master, mid)?;
                }
                buf.clear();
                put_u8(&mut *buf, u8::from(is_linked));
                put_u32(&mut *buf, mid);
                put_u32(&mut *buf, main_rel_id);
                put_str(&mut *buf, title);
                put_i32(&mut *buf, year);
                put_u32(&mut *buf, genres.len() as u32);
                for g in &genres {
                    put_str(&mut *buf, g);
                }
                put_u32(&mut *buf, styles.len() as u32);
                for s in &styles {
                    put_str(&mut *buf, s);
                }
                let ac_len = anames.len().min(aids.len());
                put_u32(&mut *buf, ac_len as u32);
                for i in 0..ac_len {
                    let da_id = aids[i];
                    let id_str = if da_id > 0 {
                        lookups.discogs_artist_person_key(da_id)
                    } else {
                        "da:0".to_owned()
                    };
                    put_str(&mut *buf, &id_str);
                    put_str(&mut *buf, strip_discogs_disambig(&anames[i]));
                }
                sink.push(&key, TAG_DC_MASTER_META, buf)?;
            }
            Ok(())
        },
    )?;

    Ok(())
}

/// Primary Discogs pass: stream `discogs_*_releases.xml.gz` ONCE
/// (EOF-drained `MultiGzDecoder`) to extract full releases, `<sub_tracks>`,
/// release+track `<extraartists>` (with `<anv>`), studios, and eligible
/// unlinked standalones into the 64 album buckets.
#[allow(clippy::too_many_arguments)]
fn stream_discogs_releases_from_xml(
    xml_path: &Path,
    lookups: &SharedLookups,
    set_links: &HashMap<u32, Vec<SetLink>>,
    derived_links: &DerivedLinksMap,
    unlinked_master_main_rids: &HashMap<u32, u32>,
    emitted_standalone_rids: &mut HashSet<u32>,
    link_log: &mut LinkLog,
    sink: &mut BucketFragSink,
    buf: &mut Vec<u8>,
) -> Result<(u64, u64), CompilerError> {
    let mut linked_lone_rids: HashSet<u32> = HashSet::new();
    let mut rgs_with_lone_selector: HashSet<[u8; 16]> = HashSet::new();

    stream_discogs_releases_xml(xml_path, |rel| {
        route_set_credits(&rel, set_links, link_log, sink, buf)?;
        route_edition(&rel, lookups, link_log, sink, buf)?;
        route_parsed_discogs_release(
            &rel,
            lookups,
            derived_links,
            unlinked_master_main_rids,
            emitted_standalone_rids,
            &mut linked_lone_rids,
            &mut rgs_with_lone_selector,
            link_log,
            sink,
            buf,
        )
    })?;

    Ok((
        linked_lone_rids.len() as u64,
        rgs_with_lone_selector.len() as u64,
    ))
}

#[allow(clippy::too_many_arguments)]
fn route_parsed_discogs_release(
    rel: &ParsedDiscogsRelease,
    lookups: &SharedLookups,
    derived_links: &DerivedLinksMap,
    unlinked_master_main_rids: &HashMap<u32, u32>,
    emitted_standalone_rids: &mut HashSet<u32>,
    linked_lone_rids: &mut HashSet<u32>,
    rgs_with_lone_selector: &mut HashSet<[u8; 16]>,
    link_log: &mut LinkLog,
    sink: &mut BucketFragSink,
    buf: &mut Vec<u8>,
) -> Result<(), CompilerError> {
    let rid = rel.release_id;
    let mut targets: Vec<String> = Vec::new();
    let mut emit_standalone_hdr = false;
    let mut emit_display_tracks = false;
    let mut mark_lone_linked = false;

    if let Some(mid) = rel.master_id {
        if let Some(rg_list) = lookups.dc_master_to_rg_gids.get(&mid) {
            for rg_b in rg_list {
                targets.push(format!("m:{}", format_uuid_bytes(rg_b)));
            }
        } else if let Some(mb_key) = derived_links.dc_master_to_mb_key.get(&mid) {
            targets.push(mb_key.clone());
        } else {
            targets.push(format!("dm:{mid}"));
            if unlinked_master_main_rids.get(&rid) == Some(&mid) {
                emit_display_tracks = true;
            }
        }
    } else if let rgs @ [_, ..] = &lookups.lone_rel_rg_gids(rid)[..] {
        linked_lone_rids.insert(rid);
        rgs_with_lone_selector.extend(rgs);
        targets.extend(rgs.iter().map(|g| format!("m:{}", format_uuid_bytes(g))));
        mark_lone_linked = true;
    } else if let Some(mb_key) = derived_links.dc_rel_to_mb_key.get(&rid) {
        targets.push(mb_key.clone());
        mark_lone_linked = true;
    } else if lookups.dc_rel_to_mb_rel_id.contains_key(&rid) {
        // An edition gives its album something, and is in the log for that.
        if lookups.edition_rg_gids(rid).is_empty()
            && let Some(gid) = lookups.dc_rel_to_rg_gid(rid)
        {
            let key = format!("m:{}", format_uuid_bytes(&gid));
            link_log.write(&key, LinkUse::Address, rid)?;
        }
        return Ok(());
    } else if is_eligible_standalone_release(rel.track_count(), rel.has_classed_credit()) {
        targets.push(format!("dr:{rid}"));
        emitted_standalone_rids.insert(rid);
        emit_standalone_hdr = true;
        emit_display_tracks = true;
    } else {
        return Ok(());
    }

    if targets.is_empty() {
        return Ok(());
    }

    let (used, id) = match rel.master_id {
        Some(mid) => (LinkUse::ReleaseOfMaster, mid),
        None => (LinkUse::Release, rid),
    };
    for key in targets.iter().filter(|k| k.starts_with("m:")) {
        link_log.write(key, used, id)?;
    }
    for key in &targets {
        if emit_standalone_hdr {
            buf.clear();
            put_u32(&mut *buf, rid);
            put_str(&mut *buf, &rel.title);
            put_i32(&mut *buf, rel.year.unwrap_or(0));
            put_u32(&mut *buf, rel.genres.len() as u32);
            for g in &rel.genres {
                put_str(&mut *buf, g);
            }
            put_u32(&mut *buf, rel.styles.len() as u32);
            for s in &rel.styles {
                put_str(&mut *buf, s);
            }
            let ac_len = rel.artist_names.len().min(rel.artist_ids.len());
            put_u32(&mut *buf, ac_len as u32);
            for i in 0..ac_len {
                let da_id = rel.artist_ids[i];
                let id_str = if da_id > 0 {
                    lookups.discogs_artist_person_key(da_id)
                } else {
                    "da:0".to_owned()
                };
                put_str(&mut *buf, &id_str);
                put_str(&mut *buf, strip_discogs_disambig(&rel.artist_names[i]));
            }
            sink.push(key, TAG_DC_STANDALONE_HDR, buf)?;
        }

        if mark_lone_linked {
            buf.clear();
            put_u32(&mut *buf, rid);
            sink.push(key, TAG_DC_LONE_LINKED_REL, buf)?;
        }

        push_dc_part_rows(key, rel, sink, buf)?;

        if emit_display_tracks {
            for tr in &rel.tracks {
                let ds = tr
                    .duration_ms
                    .map_or(u32::MAX, |ms| u32::from(ms_to_ds(u64::from(ms))));
                buf.clear();
                put_u32(&mut *buf, 1);
                put_u32(&mut *buf, tr.seq);
                put_str(&mut *buf, &tr.title);
                put_u32(&mut *buf, ds);
                put_str(&mut *buf, "");
                sink.push(key, TAG_TRACK, buf)?;
            }
        }

        push_studios(key, rel, sink, buf)?;
    }

    Ok(())
}

fn push_studios(
    key: &str,
    rel: &ParsedDiscogsRelease,
    sink: &mut BucketFragSink,
    buf: &mut Vec<u8>,
) -> Result<(), CompilerError> {
    for st in &rel.studios {
        buf.clear();
        put_str(&mut *buf, &st.kind);
        put_str(&mut *buf, &st.name);
        put_u32(&mut *buf, st.company_id);
        sink.push(key, TAG_DC_STUDIO, buf)?;
    }
    Ok(())
}

/// Sends a release to the albums that have it as an edition. It is routed with its
/// master, or as one without, besides.
fn route_edition(
    rel: &ParsedDiscogsRelease,
    lookups: &SharedLookups,
    link_log: &mut LinkLog,
    sink: &mut BucketFragSink,
    buf: &mut Vec<u8>,
) -> Result<(), CompilerError> {
    for gid in lookups.edition_rg_gids(rel.release_id) {
        let key = format!("m:{}", format_uuid_bytes(&gid));
        link_log.write(&key, LinkUse::Release, rel.release_id)?;
        put_edition(buf, rel.release_id, &rel.genres, &rel.styles);
        sink.push(&key, TAG_DC_LONE_LINKED_REL, buf)?;
        push_dc_part_rows(&key, rel, sink, buf)?;
        push_studios(&key, rel, sink, buf)?;
    }
    Ok(())
}

/// A linked release with the genres and styles that an album otherwise has from the master.
fn put_edition(buf: &mut Vec<u8>, rid: u32, genres: &[String], styles: &[String]) {
    buf.clear();
    put_u32(&mut *buf, rid);
    for names in [genres, styles] {
        put_u32(&mut *buf, names.len() as u32);
        for name in names {
            put_str(&mut *buf, name);
        }
    }
}

/// A release's rows for the album's `dc_p`.
fn push_dc_part_rows(
    key: &str,
    rel: &ParsedDiscogsRelease,
    sink: &mut BucketFragSink,
    buf: &mut Vec<u8>,
) -> Result<(), CompilerError> {
    let rid = rel.release_id;
    let artist_ids_pipe = rel
        .artist_ids
        .iter()
        .copied()
        .filter(|&id| id > 0)
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join("|");

    // Always emit `TAG_DC_PART_RELEASE` (for group acts `a` and selected release set).
    buf.clear();
    put_u32(&mut *buf, rid);
    put_u32(&mut *buf, rel.master_id.unwrap_or(0));
    put_str(&mut *buf, &artist_ids_pipe);
    sink.push(key, TAG_DC_PART_RELEASE, buf)?;

    // Lossless optimization: `atlas-credits::discogs` only reads tracks for
    // editions that carry credits (editions with zero credits are left out).
    if rel.credits.is_empty() {
        return Ok(());
    }
    for tr in &rel.tracks {
        buf.clear();
        put_u32(&mut *buf, rid);
        put_u32(&mut *buf, tr.seq);
        put_str(&mut *buf, &tr.position);
        put_str(&mut *buf, &tr.title);
        sink.push(key, TAG_DC_PART_TRACK, buf)?;
    }
    for c in &rel.credits {
        buf.clear();
        put_u32(&mut *buf, rid);
        put_str(&mut *buf, &c.track_pos);
        put_u32(&mut *buf, c.artist_id.unwrap_or(0));
        put_str(&mut *buf, &c.artist_name);
        put_str(&mut *buf, &c.role);
        put_str(&mut *buf, &c.credited_as);
        sink.push(key, TAG_DC_PART_CREDIT, buf)?;
    }
    Ok(())
}

/// Sends a set's credits to the albums in it, and a volume's to its album. The
/// release is routed as an entry of its own besides.
fn route_set_credits(
    rel: &ParsedDiscogsRelease,
    set_links: &HashMap<u32, Vec<SetLink>>,
    link_log: &mut LinkLog,
    sink: &mut BucketFragSink,
    buf: &mut Vec<u8>,
) -> Result<(), CompilerError> {
    let links = set_links.get(&rel.release_id);
    let links = links.filter(|_| !rel.credits.is_empty());
    for link in links.into_iter().flatten() {
        let Some(edition) = link.edition(rel).filter(|e| !e.credits.is_empty()) else {
            continue;
        };
        buf.clear();
        put_u32(&mut *buf, rel.release_id);
        put_u8(&mut *buf, u8::from(link.is_volume));
        let used = if link.is_volume {
            LinkUse::Volume
        } else {
            LinkUse::Set
        };
        link_log.write(&link.album.key, used, rel.release_id)?;
        sink.push(&link.album.key, TAG_DC_SET_REL, buf)?;
        push_dc_part_rows(&link.album.key, &edition, sink, buf)?;
    }
    Ok(())
}

/// PostgreSQL fallback when `--discogs-releases-xml` is not supplied (uses
/// `discogs.release`, `discogs.release_track`, `discogs.release_credit` without
/// `<anv>`, studio companies or the credits of sets).
fn stream_discogs_releases_from_pg(
    pg: &PgClient,
    lookups: &SharedLookups,
    derived_links: &DerivedLinksMap,
    unlinked_master_main_rids: &HashMap<u32, u32>,
    emitted_standalone_rids: &mut HashSet<u32>,
    sink: &mut BucketFragSink,
    buf: &mut Vec<u8>,
) -> Result<(u64, u64), CompilerError> {
    let mut rel_targets: HashMap<u32, Vec<String>> = HashMap::new();
    let mut linked_lone_rids: HashSet<u32> = HashSet::new();
    let mut rgs_with_lone_selector: HashSet<[u8; 16]> = HashSet::new();

    pg.stream_copy(
        "albums.dc_pg_releases",
        "SELECT r.id, COALESCE(r.master_id, 0), COALESCE(r.title, ''), COALESCE(r.year, 0), \
                COALESCE(r.genres::text, '{}'), COALESCE(r.styles::text, '{}'), \
                COALESCE(r.artist_ids::text, '{}'), COALESCE(r.artist_names::text, '{}'), \
                COALESCE(r.track_count, 0), \
                EXISTS (SELECT 1 FROM discogs.release_credit c WHERE c.release_id = r.id) \
         FROM discogs.release r",
        |row| {
            let rid = row.req_u32(0, "dc_pg_rel")?;
            let mid = row.opt_u32(1).unwrap_or(0);
            let title = row.str_or_empty(2);
            let year = row.opt_i32(3).unwrap_or(0);
            let genres = parse_pg_text_array(row.str_or_empty(4));
            let styles = parse_pg_text_array(row.str_or_empty(5));
            let aids = parse_pg_u32_array(row.str_or_empty(6));
            let anames = parse_pg_text_array(row.str_or_empty(7));
            let tc = row.opt_u32(8).unwrap_or(0);
            let has_cred = row.opt_bool(9).unwrap_or(false);

            let mut targets: Vec<String> = Vec::new();
            let mut is_standalone_dr = false;
            let mut is_lone_linked = false;
            let editions = lookups.edition_rg_gids(rid);
            let album_key = |g: &[u8; 16]| format!("m:{}", format_uuid_bytes(g));
            let editions: Vec<String> = editions.iter().map(album_key).collect();

            if mid > 0 {
                if let Some(rg_list) = lookups.dc_master_to_rg_gids.get(&mid) {
                    for rg_b in rg_list {
                        targets.push(format!("m:{}", format_uuid_bytes(rg_b)));
                    }
                } else if let Some(mb_key) = derived_links.dc_master_to_mb_key.get(&mid) {
                    targets.push(mb_key.clone());
                } else {
                    targets.push(format!("dm:{mid}"));
                }
            } else if let rgs @ [_, ..] = &lookups.lone_rel_rg_gids(rid)[..] {
                linked_lone_rids.insert(rid);
                rgs_with_lone_selector.extend(rgs);
                targets.extend(rgs.iter().map(|g| format!("m:{}", format_uuid_bytes(g))));
                is_lone_linked = true;
            } else if let Some(mb_key) = derived_links.dc_rel_to_mb_key.get(&rid) {
                targets.push(mb_key.clone());
                is_lone_linked = true;
            } else if lookups.dc_rel_to_mb_rel_id.contains_key(&rid) {
                // Its redirect opens an album, so it has no page of its own.
                if editions.is_empty() {
                    return Ok(());
                }
            } else if lookups.is_eligible_standalone(rid, tc) {
                targets.push(format!("dr:{rid}"));
                emitted_standalone_rids.insert(rid);
                is_standalone_dr = true;
            } else {
                return Ok(());
            }

            targets.extend_from_slice(&editions);
            let artist_ids_pipe = aids
                .iter()
                .copied()
                .filter(|&id| id > 0)
                .map(|id| id.to_string())
                .collect::<Vec<_>>()
                .join("|");

            for key in &targets {
                if is_standalone_dr {
                    buf.clear();
                    put_u32(&mut *buf, rid);
                    put_str(&mut *buf, title);
                    put_i32(&mut *buf, year);
                    put_u32(&mut *buf, genres.len() as u32);
                    for g in &genres {
                        put_str(&mut *buf, g);
                    }
                    put_u32(&mut *buf, styles.len() as u32);
                    for s in &styles {
                        put_str(&mut *buf, s);
                    }
                    let ac_len = anames.len().min(aids.len());
                    put_u32(&mut *buf, ac_len as u32);
                    for i in 0..ac_len {
                        let da_id = aids[i];
                        let id_str = if da_id > 0 {
                            lookups.discogs_artist_person_key(da_id)
                        } else {
                            "da:0".to_owned()
                        };
                        put_str(&mut *buf, &id_str);
                        put_str(&mut *buf, strip_discogs_disambig(&anames[i]));
                    }
                    sink.push(key, TAG_DC_STANDALONE_HDR, buf)?;
                }
                if editions.contains(key) {
                    put_edition(buf, rid, &genres, &styles);
                    sink.push(key, TAG_DC_LONE_LINKED_REL, buf)?;
                } else if is_lone_linked {
                    buf.clear();
                    put_u32(&mut *buf, rid);
                    sink.push(key, TAG_DC_LONE_LINKED_REL, buf)?;
                }
                buf.clear();
                put_u32(&mut *buf, rid);
                put_u32(&mut *buf, mid);
                put_str(&mut *buf, &artist_ids_pipe);
                sink.push(key, TAG_DC_PART_RELEASE, buf)?;
            }
            if has_cred || is_standalone_dr || unlinked_master_main_rids.contains_key(&rid) {
                rel_targets.insert(rid, targets);
            }
            Ok(())
        },
    )?;

    pg.stream_copy(
        "albums.dc_pg_tracks",
        "SELECT release_id, seq, COALESCE(position, ''), COALESCE(title, ''), \
                COALESCE(duration_s, -1) \
         FROM discogs.release_track",
        |row| {
            let rid = row.req_u32(0, "dc_pg_tr")?;
            let Some(targets) = rel_targets.get(&rid) else {
                return Ok(());
            };
            let seq = row.opt_u32(1).unwrap_or(1);
            let pos = row.str_or_empty(2);
            let title = row.str_or_empty(3);
            let dur_s = row.opt_i32(4).unwrap_or(-1);
            let ds = if dur_s >= 0 {
                (dur_s as u32).saturating_mul(10)
            } else {
                u32::MAX
            };
            for key in targets {
                buf.clear();
                put_u32(&mut *buf, rid);
                put_u32(&mut *buf, seq);
                put_str(&mut *buf, pos);
                put_str(&mut *buf, title);
                sink.push(key, TAG_DC_PART_TRACK, buf)?;

                let master = unlinked_master_main_rids.get(&rid);
                let is_main = master.is_some_and(|mid| *key == format!("dm:{mid}"));
                if key.starts_with("dr:") || is_main {
                    buf.clear();
                    put_u32(&mut *buf, 1);
                    put_u32(&mut *buf, seq);
                    put_str(&mut *buf, title);
                    put_u32(&mut *buf, ds);
                    put_str(&mut *buf, "");
                    sink.push(key, TAG_TRACK, buf)?;
                }
            }
            Ok(())
        },
    )?;

    pg.stream_copy(
        "albums.dc_pg_credits",
        "SELECT release_id, COALESCE(track_pos, ''), COALESCE(artist_id, 0), \
                COALESCE(artist_name, ''), COALESCE(role, '') \
         FROM discogs.release_credit",
        |row| {
            let rid = row.req_u32(0, "dc_pg_cr")?;
            let Some(targets) = rel_targets.get(&rid) else {
                return Ok(());
            };
            let tpos = row.str_or_empty(1);
            let aid = row.opt_u32(2).unwrap_or(0);
            let aname = row.str_or_empty(3);
            let role = row.str_or_empty(4);
            for key in targets {
                buf.clear();
                put_u32(&mut *buf, rid);
                put_str(&mut *buf, tpos);
                put_u32(&mut *buf, aid);
                put_str(&mut *buf, aname);
                put_str(&mut *buf, role);
                put_str(&mut *buf, "");
                sink.push(key, TAG_DC_PART_CREDIT, buf)?;
            }
            Ok(())
        },
    )?;

    Ok((
        linked_lone_rids.len() as u64,
        rgs_with_lone_selector.len() as u64,
    ))
}

fn apply_album_frag(acc: &mut AlbumAcc, tag: u8, mut cur: &[u8]) {
    match tag {
        TAG_MB_HEADER => {
            let (
                Some(rg_id),
                Some(ac_id),
                Some(title),
                Some(year),
                Some(pt),
                Some(dc_m),
                Some(mb_r),
            ) = (
                get_i32(&mut cur),
                get_i32(&mut cur),
                get_str(&mut cur),
                get_i32(&mut cur),
                get_str(&mut cur),
                get_u32(&mut cur),
                get_str(&mut cur),
            )
            else {
                return;
            };
            acc.kind = "mb".to_owned();
            acc.rg_id = rg_id;
            acc.rg_ac_id = ac_id;
            acc.title = title.to_owned();
            if year > 0 {
                acc.year = Some(year);
            }
            if !pt.is_empty() {
                acc.pt = Some(pt.to_owned());
            }
            if dc_m > 0 {
                acc.dc_m = Some(dc_m);
            }
            if !mb_r.is_empty() {
                acc.mb_r = Some(mb_r.to_owned());
            }
        }
        TAG_MB_AC => {
            let (Some(pos), Some(id), Some(name)) =
                (get_u32(&mut cur), get_str(&mut cur), get_str(&mut cur))
            else {
                return;
            };
            acc.ac.push((pos, id.to_owned(), name.to_owned()));
        }
        TAG_MB_SEC_TYPE => {
            if let Some(st) = get_str(&mut cur) {
                acc.st.insert(st.to_owned());
            }
        }
        TAG_MB_GENRE => {
            if let Some(g) = get_str(&mut cur) {
                acc.genres.insert(g.to_owned());
            }
        }
        TAG_TRACK => {
            let (Some(d), Some(p), Some(t), Some(ds_raw), Some(rec)) = (
                get_u32(&mut cur),
                get_u32(&mut cur),
                get_str(&mut cur),
                get_u32(&mut cur),
                get_str(&mut cur),
            ) else {
                return;
            };
            let ds = (ds_raw != u32::MAX).then_some(ds_raw);
            let rec_opt = (!rec.is_empty()).then(|| rec.to_owned());
            acc.tracks.push((d, p, t.to_owned(), ds, rec_opt));
        }
        TAG_MB_URL => {
            let (Some(prio), Some(kind), Some(url)) =
                (get_u8(&mut cur), get_str(&mut cur), get_str(&mut cur))
            else {
                return;
            };
            let entry = acc.urls_by_kind.entry(kind.to_owned()).or_default();
            if prio == 1 {
                entry.0.insert(url.to_owned());
            } else {
                entry.1.insert(url.to_owned());
            }
        }
        TAG_MB_PLACE => {
            let (Some(k), Some(n), Some(area)) =
                (get_str(&mut cur), get_str(&mut cur), get_str(&mut cur))
            else {
                return;
            };
            acc.places.insert((
                k.to_owned(),
                n.to_owned(),
                (!area.is_empty()).then(|| area.to_owned()),
            ));
        }
        TAG_MB_SERIES => {
            let (Some(id), Some(n)) = (get_str(&mut cur), get_str(&mut cur)) else {
                return;
            };
            acc.series.insert((id.to_owned(), n.to_owned()));
        }
        TAG_MB_ISWC => {
            if let Some(code) = get_str(&mut cur) {
                acc.iswc.insert(code.to_owned());
            }
        }
        TAG_MB_LINEAGE => {
            let (Some(k), Some(rec)) = (get_str(&mut cur), get_str(&mut cur)) else {
                return;
            };
            acc.lineage.insert((k.to_owned(), rec.to_owned()));
        }
        TAG_DC_MASTER_META => {
            let (Some(is_linked), Some(mid), Some(_main_rel), Some(title), Some(year)) = (
                get_u8(&mut cur),
                get_u32(&mut cur),
                get_u32(&mut cur),
                get_str(&mut cur),
                get_i32(&mut cur),
            ) else {
                return;
            };
            let Some(ng) = get_u32(&mut cur) else { return };
            let mut m_genres = Vec::with_capacity(ng as usize);
            for _ in 0..ng {
                if let Some(g) = get_str(&mut cur)
                    && !g.is_empty()
                {
                    m_genres.push(g.to_owned());
                }
            }
            let Some(ns) = get_u32(&mut cur) else { return };
            let mut m_styles = Vec::with_capacity(ns as usize);
            for _ in 0..ns {
                if let Some(s) = get_str(&mut cur)
                    && !s.is_empty()
                {
                    m_styles.push(s.to_owned());
                }
            }
            let Some(nac) = get_u32(&mut cur) else { return };
            let mut acs = Vec::with_capacity(nac as usize);
            for i in 0..nac {
                let (Some(id), Some(name)) = (get_str(&mut cur), get_str(&mut cur)) else {
                    return;
                };
                acs.push((i, id.to_owned(), name.to_owned()));
            }
            if is_linked != 0
                && let Some(canon_mid) = acc.dc_m
                && canon_mid != mid
            {
                return;
            }
            for g in m_genres {
                acc.genres.insert(g);
            }
            for s in m_styles {
                acc.styles.insert(s);
            }
            acc.dc_m = Some(mid);
            if is_linked == 0 {
                acc.kind = "dm".to_owned();
                acc.title = title.to_owned();
                if year > 0 {
                    acc.year = Some(year);
                }
                if acc.ac.is_empty() {
                    acc.ac = acs;
                }
            }
        }
        TAG_DC_STANDALONE_HDR => {
            let (Some(rid), Some(title), Some(year)) =
                (get_u32(&mut cur), get_str(&mut cur), get_i32(&mut cur))
            else {
                return;
            };
            let Some(ng) = get_u32(&mut cur) else { return };
            for _ in 0..ng {
                if let Some(g) = get_str(&mut cur)
                    && !g.is_empty()
                {
                    acc.genres.insert(g.to_owned());
                }
            }
            let Some(ns) = get_u32(&mut cur) else { return };
            for _ in 0..ns {
                if let Some(s) = get_str(&mut cur)
                    && !s.is_empty()
                {
                    acc.styles.insert(s.to_owned());
                }
            }
            let Some(nac) = get_u32(&mut cur) else { return };
            for i in 0..nac {
                let (Some(id), Some(name)) = (get_str(&mut cur), get_str(&mut cur)) else {
                    return;
                };
                acc.ac.push((i, id.to_owned(), name.to_owned()));
            }
            acc.kind = "dr".to_owned();
            acc.title = title.to_owned();
            acc.dc_standalone_rid = Some(rid);
            if year > 0 {
                acc.year = Some(year);
            }
        }
        TAG_DC_STUDIO => {
            let (Some(k), Some(n), Some(cid)) =
                (get_str(&mut cur), get_str(&mut cur), get_u32(&mut cur))
            else {
                return;
            };
            acc.st_co
                .insert((k.to_owned(), n.to_owned(), (cid > 0).then_some(cid)));
        }
        TAG_MB_PART_REL => {
            let (Some(rel_id), Some(rel_gid), Some(ac_id)) =
                (get_i32(&mut cur), get_str(&mut cur), get_i32(&mut cur))
            else {
                return;
            };
            if rel_id > 0 {
                acc.mb_releases.push(MbReleaseRow {
                    id: rel_id.to_string(),
                    gid: rel_gid.to_owned(),
                    release_group: String::new(),
                    artist_credit: if ac_id > 0 {
                        ac_id.to_string()
                    } else {
                        String::new()
                    },
                });
            }
        }
        TAG_MB_PART_ACN => {
            let (Some(ac_id), Some(agid)) = (get_i32(&mut cur), get_str(&mut cur)) else {
                return;
            };
            if ac_id > 0 {
                acc.mb_credit_names.insert((ac_id, agid.to_owned()));
            }
        }
        TAG_MB_PART_TRACK => {
            let (Some(rel_id), Some(med_pos), Some(tr_pos), Some(name), Some(rec), Some(tgid)) = (
                get_i32(&mut cur),
                get_u32(&mut cur),
                get_u32(&mut cur),
                get_str(&mut cur),
                get_str(&mut cur),
                get_str(&mut cur),
            ) else {
                return;
            };
            if rel_id > 0 && med_pos > 0 && tr_pos > 0 {
                acc.mb_part_tracks.push(MbTrackRow {
                    release: rel_id.to_string(),
                    medium: med_pos.to_string(),
                    position: tr_pos.to_string(),
                    name: name.to_owned(),
                    recording: rec.to_owned(),
                    track: tgid.to_owned(),
                });
            }
        }
        TAG_MB_PART_REL_REL => {
            let Some(rel_id) = get_i32(&mut cur) else {
                return;
            };
            let (Some(rel_type), Some(attrs), Some(artist), Some(name), Some(credit)) = (
                get_str(&mut cur),
                get_str(&mut cur),
                get_str(&mut cur),
                get_str(&mut cur),
                get_str(&mut cur),
            ) else {
                return;
            };
            if rel_id > 0 {
                acc.mb_release_rels.push(MbReleaseRelRow {
                    release: rel_id.to_string(),
                    rel_type: rel_type.to_owned(),
                    attributes: attrs.to_owned(),
                    artist: artist.to_owned(),
                    name: name.to_owned(),
                    credit: credit.to_owned(),
                });
            }
        }
        TAG_MB_PART_REC_REL => {
            let (Some(rec), Some(rel_type), Some(attrs), Some(artist), Some(name), Some(credit)) = (
                get_str(&mut cur),
                get_str(&mut cur),
                get_str(&mut cur),
                get_str(&mut cur),
                get_str(&mut cur),
                get_str(&mut cur),
            ) else {
                return;
            };
            acc.mb_recording_rels.push(MbRecordingRelRow {
                recording: rec.to_owned(),
                rel_type: rel_type.to_owned(),
                attributes: attrs.to_owned(),
                artist: artist.to_owned(),
                name: name.to_owned(),
                credit: credit.to_owned(),
            });
        }
        TAG_MB_PART_PERF => {
            let (Some(rec), Some(work_id)) = (get_str(&mut cur), get_i32(&mut cur)) else {
                return;
            };
            if work_id > 0 {
                acc.mb_performances.push(MbPerformanceRow {
                    recording: rec.to_owned(),
                    work: work_id.to_string(),
                });
            }
        }
        TAG_MB_PART_WORK_REL => {
            let (
                Some(work_id),
                Some(rel_type),
                Some(attrs),
                Some(artist),
                Some(name),
                Some(credit),
            ) = (
                get_i32(&mut cur),
                get_str(&mut cur),
                get_str(&mut cur),
                get_str(&mut cur),
                get_str(&mut cur),
                get_str(&mut cur),
            )
            else {
                return;
            };
            if work_id > 0 {
                acc.mb_work_rels.push(MbWorkRelRow {
                    work: work_id.to_string(),
                    rel_type: rel_type.to_owned(),
                    attributes: attrs.to_owned(),
                    artist: artist.to_owned(),
                    name: name.to_owned(),
                    credit: credit.to_owned(),
                });
            }
        }
        TAG_DC_PART_RELEASE => {
            let (Some(rid), Some(mid), Some(aids)) =
                (get_u32(&mut cur), get_u32(&mut cur), get_str(&mut cur))
            else {
                return;
            };
            if rid > 0 {
                acc.dc_part_releases.push(DiscogsReleaseRow {
                    id: rid.to_string(),
                    master_id: if mid > 0 {
                        mid.to_string()
                    } else {
                        String::new()
                    },
                    artist_ids: aids.to_owned(),
                });
            }
        }
        TAG_DC_PART_TRACK => {
            let (Some(rid), Some(seq), Some(pos), Some(title)) = (
                get_u32(&mut cur),
                get_u32(&mut cur),
                get_str(&mut cur),
                get_str(&mut cur),
            ) else {
                return;
            };
            if rid > 0 && seq > 0 {
                acc.dc_part_tracks.push(DiscogsTrackRow {
                    release_id: rid.to_string(),
                    seq: seq.to_string(),
                    position: pos.to_owned(),
                    title: title.to_owned(),
                });
            }
        }
        TAG_DC_PART_CREDIT => {
            let (Some(rid), Some(tpos), Some(aid), Some(aname), Some(role), Some(anv)) = (
                get_u32(&mut cur),
                get_str(&mut cur),
                get_u32(&mut cur),
                get_str(&mut cur),
                get_str(&mut cur),
                get_str(&mut cur),
            ) else {
                return;
            };
            if rid > 0 {
                acc.dc_part_credits.push(DiscogsCreditRow {
                    release_id: rid.to_string(),
                    track_pos: tpos.to_owned(),
                    artist_id: if aid > 0 {
                        aid.to_string()
                    } else {
                        String::new()
                    },
                    artist_name: aname.to_owned(),
                    role: role.to_owned(),
                    credited_as: anv.to_owned(),
                });
            }
        }
        TAG_DC_DERIVED_LINK => {
            let (Some(tier), Some(dc_id)) = (get_str(&mut cur), get_str(&mut cur)) else {
                return;
            };
            if let Some(rest) = dc_id.strip_prefix("dm:")
                && let Ok(mid) = rest.parse::<u32>()
                && acc.dc_m.is_none()
            {
                acc.dc_m = Some(mid);
            }
            acc.derived_link = Some(DerivedLink {
                tier: tier.to_owned(),
                dc_id: dc_id.to_owned(),
            });
        }
        TAG_DC_MULTI_RG_EXTRA => {
            acc.is_extra_multi_rg_copy = true;
        }
        TAG_DC_LONE_LINKED_REL => {
            if let Some(rid) = get_u32(&mut cur)
                && rid > 0
            {
                acc.dc_linked_lone_rids.insert(rid);
                for names in [&mut acc.genres, &mut acc.styles] {
                    let count = get_u32(&mut cur).unwrap_or(0);
                    names.extend((0..count).filter_map(|_| get_str(&mut cur).map(str::to_owned)));
                }
            }
        }
        TAG_DC_SET_REL => {
            if let (Some(rid), Some(is_volume)) = (get_u32(&mut cur), get_u8(&mut cur)) {
                acc.dc_set_rids.insert(rid.to_string(), is_volume != 0);
            }
        }
        _ => {}
    }
}

struct FinalizedAlbum {
    album: AlbumRecord,
    base_album: Option<AlbumRecord>,
    tr_trunc: bool,
    urls_trunc: bool,
    used_lone_selector: bool,
}

fn finalize_album_acc(
    key: &str,
    mut acc: AlbumAcc,
    lookups: &SharedLookups,
    compute_base: bool,
) -> Result<FinalizedAlbum, CompilerError> {
    // Build `MbPart` & `DiscogsPart` before moving fields out of `acc`.
    let (mb_p, mb_p_base) = build_mb_part_for_acc(key, &acc, compute_base)?;
    let (mut dc_p, mut dc_p_base, used_lone_selector) =
        build_dc_part_for_acc(&acc, lookups, compute_base)?;
    if !acc.dc_set_rids.is_empty() {
        let filled = filled_classes(mb_p.as_ref(), dc_p.as_ref());
        keep_set_credits(&mut acc.dc_part_credits, &acc.dc_set_rids, &filled);
        for rel in &mut acc.dc_part_releases {
            if acc.dc_set_rids.contains_key(&rel.id) {
                rel.master_id = acc.dc_m.map_or_else(String::new, |mid| mid.to_string());
            }
        }
        acc.dc_linked_lone_rids
            .extend(acc.dc_set_rids.keys().filter_map(|r| r.parse::<u32>().ok()));
        (dc_p, dc_p_base, _) = build_dc_part_for_acc(&acc, lookups, compute_base)?;
    }

    acc.ac
        .sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    acc.ac.dedup_by(|a, b| a.1 == b.1 && a.2 == b.2);
    let ac: Vec<ArtistCreditEntry> = acc
        .ac
        .into_iter()
        .map(|(_, id, n)| ArtistCreditEntry { id, n })
        .collect();

    // Tracks: deterministic sort by (disc, pos, title), capped at MAX_TRACKS_EMIT.
    acc.tracks.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    let tr_trunc = acc.tracks.len() > MAX_TRACKS_EMIT;
    if tr_trunc {
        acc.tracks.truncate(MAX_TRACKS_EMIT);
    }
    let tr: Vec<TrackEntry> = acc
        .tracks
        .into_iter()
        .map(|(d, p, t, ds, rec)| TrackEntry {
            d: Some(d),
            p: Some(p),
            t,
            ds,
            rec,
        })
        .collect();

    // High-value allowlisted URLs.
    let mut urls: Vec<UrlEntry> = Vec::new();
    let mut qid = acc.qid;
    for (kind, (p1, p2)) in acc.urls_by_kind {
        let chosen: Vec<String> = match kind.as_str() {
            "discogs" | "allmusic" => {
                if !p1.is_empty() {
                    p1.into_iter().collect()
                } else {
                    p2.into_iter().collect()
                }
            }
            "bandcamp" => {
                let mut v: Vec<String> = p1.iter().cloned().collect();
                for u in p2 {
                    if !p1.contains(&u) {
                        v.push(u);
                    }
                }
                v
            }
            _ => p1.into_iter().collect(),
        };
        for u in chosen {
            if kind == "wikidata"
                && qid.is_none()
                && let Some(tail) = u.rsplit('/').next()
                && let Some(digits) = tail.strip_prefix('Q')
                && let Ok(parsed) = digits.parse::<u32>()
            {
                qid = Some(parsed);
            }
            urls.push(UrlEntry { k: kind.clone(), u });
        }
    }
    urls.sort_by(|a, b| {
        url_category_priority(&a.k)
            .cmp(&url_category_priority(&b.k))
            .then_with(|| a.k.cmp(&b.k))
            .then_with(|| a.u.cmp(&b.u))
    });
    let urls_trunc = urls.len() > MAX_URLS_EMIT;
    if urls_trunc {
        urls.truncate(MAX_URLS_EMIT);
    }

    let st_co: Vec<StudioCompanyEntry> = acc
        .st_co
        .into_iter()
        .map(|(k, n, dc_id)| StudioCompanyEntry { k, n, dc_id })
        .collect();

    let mb_x_val = MbExtraData {
        places: acc
            .places
            .into_iter()
            .map(|(k, n, area)| MbPlaceEntry { k, n, area })
            .collect(),
        series: acc
            .series
            .into_iter()
            .map(|(id, n)| MbSeriesEntry { id, n })
            .collect(),
        iswc: acc.iswc.into_iter().collect(),
        lineage: acc
            .lineage
            .into_iter()
            .map(|(k, rec)| MbLineageEntry { k, rec })
            .collect(),
    };
    let mb_x = (!mb_x_val.is_empty()).then_some(mb_x_val);

    let mut seen_genres = HashSet::new();
    let mut g = Vec::with_capacity(acc.genres.len());
    for genre in acc.genres {
        if seen_genres.insert(genre.to_lowercase()) {
            g.push(genre);
        }
    }

    let truncated = tr_trunc || urls_trunc;
    let album = AlbumRecord {
        k: acc.kind,
        t: acc.title,
        y: acc.year,
        pt: acc.pt,
        st: acc.st.into_iter().collect(),
        ac,
        dc_m: acc.dc_m,
        mb_r: acc.mb_r,
        qid,
        tr,
        mb_p,
        dc_p,
        dl: acc.derived_link,
        g,
        s: acc.styles.into_iter().collect(),
        st_co,
        urls,
        mb_x,
        truncated,
    };

    let base_album = if compute_base {
        let mut base = album.clone();
        base.mb_p = mb_p_base;
        base.dc_p = dc_p_base;
        Some(base)
    } else {
        None
    };

    Ok(FinalizedAlbum {
        album,
        base_album,
        tr_trunc,
        urls_trunc,
        used_lone_selector,
    })
}

fn build_mb_part_for_acc(
    key: &str,
    acc: &AlbumAcc,
    also_base: bool,
) -> Result<(Option<MbPart>, Option<MbPart>), CompilerError> {
    let Some(rg_gid) = key.strip_prefix("m:") else {
        return Ok((None, None));
    };
    if acc.rg_id <= 0
        || acc.rg_ac_id <= 0
        || acc.mb_releases.is_empty()
        || (acc.mb_release_rels.is_empty()
            && acc.mb_recording_rels.is_empty()
            && acc.mb_work_rels.is_empty())
    {
        return Ok((None, None));
    }
    let rg_id_s = acc.rg_id.to_string();
    let mb_release: Vec<MbReleaseRow> = acc
        .mb_releases
        .iter()
        .map(|r| MbReleaseRow {
            id: r.id.clone(),
            gid: r.gid.clone(),
            release_group: rg_id_s.clone(),
            artist_credit: r.artist_credit.clone(),
        })
        .collect();
    let mb_credit_name: Vec<MbCreditNameRow> = acc
        .mb_credit_names
        .iter()
        .map(|(ac_id, gid)| MbCreditNameRow {
            artist_credit: ac_id.to_string(),
            gid: gid.clone(),
        })
        .collect();

    let tables = SourceTables {
        mb_group: vec![MbGroupRow {
            id: rg_id_s,
            gid: rg_gid.to_owned(),
            artist_credit: acc.rg_ac_id.to_string(),
        }],
        mb_release,
        mb_credit_name,
        mb_track: acc.mb_part_tracks.clone(),
        mb_release_rel: acc.mb_release_rels.clone(),
        mb_recording_rel: acc.mb_recording_rels.clone(),
        mb_work_rel: acc.mb_work_rels.clone(),
        mb_performance: acc.mb_performances.clone(),
        ..SourceTables::default()
    };

    let detail = build_mb_part(&tables, rg_gid, &BuildOptions::detail_only())
        .map_err(|e| CompilerError::InvalidArgs(format!("mb_part({key}): {e}")))?;
    let base = if also_base && detail.is_some() {
        build_mb_part(&tables, rg_gid, &BuildOptions::base())
            .map_err(|e| CompilerError::InvalidArgs(format!("mb_part_base({key}): {e}")))?
    } else {
        None
    };
    Ok((detail, base))
}

fn build_dc_part_for_acc(
    acc: &AlbumAcc,
    lookups: &SharedLookups,
    also_base: bool,
) -> Result<(Option<DiscogsPart>, Option<DiscogsPart>, bool), CompilerError> {
    if acc.dc_part_releases.is_empty() {
        return Ok((None, None, false));
    }
    if acc.dc_part_credits.is_empty() {
        // Still reject duplicate release identities or track sequences even when
        // no credits are present, rather than silently ignoring corrupt input.
        let mut seen_rids: HashSet<&str> = HashSet::with_capacity(acc.dc_part_releases.len());
        for rel in &acc.dc_part_releases {
            if !seen_rids.insert(rel.id.as_str()) {
                return Err(CompilerError::InvalidArgs(format!(
                    "duplicate discogs release id '{}'",
                    rel.id
                )));
            }
        }
        let mut seen_seqs: HashSet<(&str, &str)> = HashSet::with_capacity(acc.dc_part_tracks.len());
        for tr in &acc.dc_part_tracks {
            if !seen_seqs.insert((tr.release_id.as_str(), tr.seq.as_str())) {
                return Err(CompilerError::InvalidArgs(format!(
                    "discogs release '{}' has duplicate track seq '{}'",
                    tr.release_id, tr.seq
                )));
            }
        }
        return Ok((None, None, false));
    }

    let (selector, used_lone_selector) = if let Some(mid) = acc.dc_m {
        (DiscogsSelector::Master(mid.to_string()), false)
    } else if let Some(rid) = acc.dc_standalone_rid {
        (DiscogsSelector::Releases(vec![rid.to_string()]), false)
    } else if !acc.dc_linked_lone_rids.is_empty() {
        (
            DiscogsSelector::Releases(
                acc.dc_linked_lone_rids
                    .iter()
                    .map(|rid| rid.to_string())
                    .collect(),
            ),
            true,
        )
    } else {
        return Ok((None, None, false));
    };

    let tables = SourceTables {
        discogs_release: acc.dc_part_releases.clone(),
        discogs_track: acc.dc_part_tracks.clone(),
        discogs_credit: acc.dc_part_credits.clone(),
        ..SourceTables::default()
    };

    let detail = build_discogs_part_with_links(
        &tables,
        Arc::clone(&lookups.artist_id_links),
        &selector,
        &BuildOptions::detail_only(),
    )
    .map_err(|e| CompilerError::InvalidArgs(format!("dc_part({selector:?}): {e}")))?;

    let base = if also_base && detail.is_some() {
        build_discogs_part_with_links(
            &tables,
            Arc::clone(&lookups.artist_id_links),
            &selector,
            &BuildOptions::base(),
        )
        .map_err(|e| CompilerError::InvalidArgs(format!("dc_part_base({selector:?}): {e}")))?
    } else {
        None
    };

    let emitted_lone = used_lone_selector && detail.is_some();
    Ok((detail, base, emitted_lone))
}

fn is_sentinel_person_key(key: &str) -> bool {
    if is_special_purpose_mb_artist(key) {
        return true;
    }
    if let Some(rest) = key.strip_prefix("da:")
        && let Ok(dc_id) = rest.parse::<u32>()
    {
        return is_special_purpose_discogs_artist(dc_id);
    }
    false
}

fn record_credited_dc_artist(key: &str, set: &mut HashSet<u32>) {
    if let Some(rest) = key.strip_prefix("da:")
        && let Ok(dc_id) = rest.parse::<u32>()
    {
        set.insert(dc_id);
    }
}

fn emit_inverted_people_frags_ac_and_mb(
    album_key: &str,
    album: &AlbumRecord,
    psink: &mut BucketFragSink,
    credited_dc_artists: &mut HashSet<u32>,
) -> Result<(), CompilerError> {
    let year = album.y.unwrap_or(0);
    let pt = album.pt.as_deref().unwrap_or("");
    let mut seen_ac: HashSet<&str> = HashSet::new();

    for ac in &album.ac {
        if !seen_ac.insert(ac.id.as_str()) {
            continue;
        }
        record_credited_dc_artist(&ac.id, credited_dc_artists);
        if !is_sentinel_person_key(&ac.id) {
            push_person_dg(psink, &ac.id, album_key, &album.t, year, pt)?;
        }
    }

    if let Some(ref mb_p) = album.mb_p {
        let mut seen_mc: BTreeSet<(usize, &str)> = BTreeSet::new();
        for (code, entries) in &mb_p.c {
            for &(p_idx, _) in entries {
                seen_mc.insert((p_idx, code.as_str()));
            }
        }
        for (_, row) in &mb_p.r {
            for (code, entries) in row {
                for &[p_idx] in entries {
                    seen_mc.insert((p_idx, code.as_str()));
                }
            }
        }
        for (p_idx, code) in seen_mc {
            if let Some((mb_gid, _, _)) = mb_p.p.get(p_idx)
                && is_mbid(mb_gid)
            {
                let pkey = format!("a:{mb_gid}");
                if !is_sentinel_person_key(&pkey) {
                    push_person_mc_role(psink, &pkey, album_key, &album.t, year, code)?;
                }
            }
        }
    }

    Ok(())
}

fn emit_inverted_people_frags_dc(
    album_key: &str,
    album: &AlbumRecord,
    derived_entries: &[(String, atlas_credits::roles::RoleClass)],
    psink: &mut BucketFragSink,
    credited_dc_artists: &mut HashSet<u32>,
) -> Result<(), CompilerError> {
    let year = album.y.unwrap_or(0);
    for (person_key, class) in derived_entries {
        let pkey = if is_mbid(person_key) {
            format!("a:{person_key}")
        } else if let Ok(dc_id) = person_key.parse::<u32>()
            && dc_id > 0
        {
            credited_dc_artists.insert(dc_id);
            format!("da:{dc_id}")
        } else {
            continue;
        };
        if !is_sentinel_person_key(&pkey) {
            push_person_dc(psink, &pkey, album_key, &album.t, year, class.code())?;
        }
    }
    Ok(())
}

/// Assemble an `AlbumRecord` directly from raw fragment payloads (exposed for tests).
pub fn assemble_album_from_frags(
    key: &str,
    frags: &[(u8, &[u8])],
    lookups: &SharedLookups,
) -> Result<(AlbumRecord, bool, bool), CompilerError> {
    let mut acc = AlbumAcc::default();
    for &(tag, payload) in frags {
        apply_album_frag(&mut acc, tag, payload);
    }
    let fin = finalize_album_acc(key, acc, lookups, false)?;
    Ok((fin.album, fin.tr_trunc, fin.urls_trunc))
}

/// Kept public for unit testing Discogs year parsing helper reuse.
pub fn parse_discogs_year(s: &str) -> Option<i32> {
    parse_year_prefix(s)
}

/// Compute shard bucket index for an album key (exposed for tests).
pub fn album_bucket_for_key(key: &str) -> Result<usize, CompilerError> {
    let n_shards = NamespaceId::Albums.spec().default_n_shards;
    let n_buckets = super_bucket_count(n_shards);
    let spb = n_shards / (n_buckets as u32);
    let sid = shard_id(key.as_bytes(), n_shards)?;
    Ok((sid / spb) as usize)
}

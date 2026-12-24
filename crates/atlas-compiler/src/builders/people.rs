use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use atlas_format::caps::{CorpusCensus, MAX_CREDITS_EMIT, MAX_URLS_EMIT};
use atlas_format::dur_ds::{format_uuid_bytes, parse_uuid_bytes};
use atlas_format::manifest::NamespaceMeta;
use atlas_format::records::{DiscogsArtistGraph, LifeSpan, PersonRecord, UrlEntry};
use atlas_format::registry::{NamespaceId, shard_id};
use atlas_format::sentinels::{is_special_purpose_discogs_artist, is_special_purpose_mb_artist};
use serde_json::{Value, json};

use crate::census::{NamespaceStats, observe_person_census};
use crate::discogs_xml::stream_discogs_artists_xml;
use crate::error::CompilerError;
use crate::frag_io::{
    BucketFragSink, FragWriter, finish_frag_writers, frag_writer, get_i32, get_str, get_u8,
    get_u32, put_i32, put_str, put_u8, put_u32, read_bucket_frags,
};
use crate::helpers::{
    UrlFilterCounts, classify_mb_artist_url_detailed, format_mb_date, mb_artist_type_name,
    strip_discogs_disambig, url_category_priority,
};
use crate::lookups::SharedLookups;
use crate::parquet_io::{
    for_each_parquet_row, parquet_has_table, resolve_parquet_files, row_opt_i32, row_opt_string,
};
use crate::pg::PgClient;
use crate::shard_writer::{
    BlobStore, StreamingShardFinalizer, collect_samples_from_shards, super_bucket_count,
    train_namespace_dict,
};

const TAG_DG: u8 = 1;
const TAG_DC: u8 = 3;
const TAG_MB_HDR: u8 = 4;
const TAG_DC_HDR: u8 = 5;
const TAG_URL: u8 = 6;
const TAG_IPI: u8 = 7;
const TAG_ISNI: u8 = 8;
const TAG_REL_MB: u8 = 9;
const TAG_DC_GRAPH: u8 = 10;
const TAG_DC_NV: u8 = 11;
const TAG_MC_ROLE: u8 = 12;

/// Append an inverted discography (`dg`) entry into the people fragment sink.
pub fn push_person_dg(
    sink: &mut BucketFragSink,
    person_key: &str,
    album_key: &str,
    title: &str,
    year: i32,
    pt: &str,
) -> Result<(), CompilerError> {
    let mut buf = Vec::with_capacity(album_key.len() + title.len() + pt.len() + 20);
    put_str(&mut buf, album_key);
    put_str(&mut buf, title);
    put_i32(&mut buf, year);
    put_str(&mut buf, pt);
    sink.push(person_key, TAG_DG, &buf)
}

/// Append an inverted MusicBrainz role-class credit (`mc`) entry into
/// the people fragment sink (`{"id": album, "t": title, "y?": year, "r": class}`).
pub fn push_person_mc_role(
    sink: &mut BucketFragSink,
    person_key: &str,
    album_key: &str,
    title: &str,
    year: i32,
    role_code: &str,
) -> Result<(), CompilerError> {
    let mut buf = Vec::with_capacity(album_key.len() + title.len() + role_code.len() + 20);
    put_str(&mut buf, album_key);
    put_str(&mut buf, title);
    put_i32(&mut buf, year);
    put_str(&mut buf, role_code);
    sink.push(person_key, TAG_MC_ROLE, &buf)
}

/// Append an inverted Discogs studio credit (`dc`) entry into the 64-bucket people sink.
pub fn push_person_dc(
    sink: &mut BucketFragSink,
    person_key: &str,
    album_key: &str,
    title: &str,
    year: i32,
    role: &str,
) -> Result<(), CompilerError> {
    let mut buf = Vec::with_capacity(album_key.len() + title.len() + role.len() + 20);
    put_str(&mut buf, album_key);
    put_str(&mut buf, title);
    put_i32(&mut buf, year);
    put_str(&mut buf, role);
    sink.push(person_key, TAG_DC, &buf)
}

/// Append-mode handle onto the `people_frags/` directory populated by `albums`.
struct AppendFragSink {
    dir: PathBuf,
    n_shards: u32,
    shards_per_bucket: u32,
    writers: Vec<FragWriter>,
}

impl AppendFragSink {
    fn open(dir: PathBuf, n_shards: u32, n_buckets: usize) -> Result<Self, CompilerError> {
        let shards_per_bucket = n_shards / (n_buckets as u32);
        let mut writers = Vec::with_capacity(n_buckets);
        for b in 0..n_buckets {
            let p = dir.join(format!("b{b:03}.bin"));
            // `albums` has made every bucket, so one that is missing is an error.
            let f = OpenOptions::new()
                .append(true)
                .open(&p)
                .map_err(|e| CompilerError::io(p.display().to_string(), e))?;
            writers.push(frag_writer(f, &p)?);
        }
        Ok(Self {
            dir,
            n_shards,
            shards_per_bucket,
            writers,
        })
    }

    fn push(&mut self, key: &str, tag: u8, payload: &[u8]) -> Result<(), CompilerError> {
        let sid = shard_id(key.as_bytes(), self.n_shards)?;
        let b = (sid / self.shards_per_bucket) as usize;
        let klen = u16::try_from(key.len()).map_err(|_| {
            CompilerError::InvalidArgs(format!("person frag key len {} overflows u16", key.len()))
        })?;
        let plen = u32::try_from(payload.len()).map_err(|_| {
            CompilerError::InvalidArgs(format!(
                "person frag payload len {} overflows u32",
                payload.len()
            ))
        })?;
        let w = &mut self.writers[b];
        let err_path = || self.dir.join(format!("b{b:03}.bin")).display().to_string();
        w.write_all(&sid.to_le_bytes())
            .map_err(|e| CompilerError::io(err_path(), e))?;
        w.write_all(&klen.to_le_bytes())
            .map_err(|e| CompilerError::io(err_path(), e))?;
        w.write_all(key.as_bytes())
            .map_err(|e| CompilerError::io(err_path(), e))?;
        w.write_all(&[tag])
            .map_err(|e| CompilerError::io(err_path(), e))?;
        w.write_all(&plen.to_le_bytes())
            .map_err(|e| CompilerError::io(err_path(), e))?;
        w.write_all(payload)
            .map_err(|e| CompilerError::io(err_path(), e))?;
        Ok(())
    }

    fn finish(self) -> Result<(), CompilerError> {
        finish_frag_writers(&self.dir, self.writers)
    }
}

type MbArtistRelKey = (String, u32, String, Option<String>, Option<String>, bool);

#[derive(Debug, Default)]
struct PersonAcc {
    has_header: bool,
    n: String,
    sn: Option<String>,
    ty: Option<String>,
    ls: Option<LifeSpan>,
    ar: Option<String>,
    dc_ids: BTreeSet<u32>,
    qid: Option<u32>,
    isni: BTreeSet<String>,
    ipi: BTreeSet<String>,
    enwiki: Option<String>,
    p18: Option<Value>,
    urls: BTreeSet<(String, String)>,
    rel_mb: BTreeSet<MbArtistRelKey>,
    dc_m: BTreeSet<u32>,
    dc_g: BTreeSet<u32>,
    dc_a: BTreeSet<u32>,
    nv: BTreeSet<String>,
    dg: BTreeMap<String, (String, i32, String)>,
    mc_roles: BTreeMap<(String, String), (String, i32)>,
    dc: BTreeMap<(String, String), (String, i32)>,
}

/// Output returned by compiling `people` (`0x0003`), including separate
/// discography maxima and filtered outbound URL counts for `BuildCensusReport`.
#[derive(Debug)]
pub struct PeopleBuildOutput {
    pub meta: NamespaceMeta,
    pub stats: NamespaceStats,
    pub census: CorpusCensus,
    pub max_discography_untruncated: usize,
    pub truncated_discography_lists: u64,
    pub url_filter_counts: UrlFilterCounts,
}

/// Compile unified `people` (`0x0003`, 131,072 shards, 64 super-buckets) from
/// the inverted credit fragments produced by `albums`.
#[allow(clippy::too_many_arguments)]
pub fn build_people(
    pg: &PgClient,
    lookups: &SharedLookups,
    mb_parquet_dir: Option<&Path>,
    discogs_artists_xml: Option<&Path>,
    frags_dir: PathBuf,
    credited_dc_artists: HashSet<u32>,
    out_dir: &Path,
    work_dir: &Path,
    gen_id: &str,
    zstd_level: i32,
    blob_store: &BlobStore,
) -> Result<PeopleBuildOutput, CompilerError> {
    let n_shards = NamespaceId::People.spec().default_n_shards;
    build_people_with_shards(
        pg,
        lookups,
        mb_parquet_dir,
        discogs_artists_xml,
        frags_dir,
        credited_dc_artists,
        out_dir,
        work_dir,
        gen_id,
        zstd_level,
        blob_store,
        n_shards,
    )
}

/// Compile unified `people` with an explicit power-of-two shard count (used by
/// production with `131,072` shards and by fast end-to-end tests).
#[allow(clippy::too_many_arguments)]
pub fn build_people_with_shards(
    pg: &PgClient,
    lookups: &SharedLookups,
    mb_parquet_dir: Option<&Path>,
    discogs_artists_xml: Option<&Path>,
    frags_dir: PathBuf,
    mut credited_dc_artists: HashSet<u32>,
    out_dir: &Path,
    work_dir: &Path,
    gen_id: &str,
    zstd_level: i32,
    blob_store: &BlobStore,
    n_shards: u32,
) -> Result<PeopleBuildOutput, CompilerError> {
    let t0 = Instant::now();
    if !n_shards.is_power_of_two() || n_shards == 0 {
        return Err(CompilerError::InvalidArgs(format!(
            "n_shards must be a power of two, got {n_shards}"
        )));
    }
    let depth = n_shards.trailing_zeros() as u8;
    let n_buckets = super_bucket_count(n_shards).min(n_shards as usize);
    let shards_per_bucket = n_shards / (n_buckets as u32);

    let mut sink = AppendFragSink::open(frags_dir.clone(), n_shards, n_buckets)?;
    let mut buf = Vec::with_capacity(512);

    // 1. Optional Discogs artists XML (`dc_g`: m/g/a IDs only, EOF-drained gzip).
    if let Some(xml_path) = discogs_artists_xml {
        stream_discogs_artist_graph(
            xml_path,
            lookups,
            &mut credited_dc_artists,
            &mut sink,
            &mut buf,
        )?;
    }

    // 2. MusicBrainz artists (`mb.artist`).
    pg.stream_copy(
        "people.mb_artist",
        "SELECT id, gid::text, name, COALESCE(sort_name, ''), COALESCE(type, 0), \
                COALESCE(area, 0), COALESCE(begin_date_year, 0), COALESCE(begin_date_month, 0), \
                COALESCE(begin_date_day, 0), COALESCE(end_date_year, 0), \
                COALESCE(end_date_month, 0), COALESCE(end_date_day, 0), COALESCE(ended, false) \
         FROM mb.artist",
        |row| {
            let aid = row.req_i32(0, "mb.artist")?;
            let gid = row.req_str(1, "mb.artist")?.to_ascii_lowercase();
            let name = row.str_or_empty(2);
            let sname = row.str_or_empty(3);
            let aty = row.opt_i32(4).unwrap_or(0);
            let area_id = row.opt_i32(5).unwrap_or(0);
            let b_date = format_mb_date(row.opt_i32(6), row.opt_i32(7), row.opt_i32(8));
            let e_date = format_mb_date(row.opt_i32(9), row.opt_i32(10), row.opt_i32(11));
            let ended = row.opt_bool(12).unwrap_or(false);

            // The mirror provides `mb.area.name`
            // (without `mb.iso_3166_1`), so `ar` emits `area.name`.
            let key = format!("a:{gid}");
            let area = lookups
                .areas
                .get(&area_id)
                .map(String::as_str)
                .unwrap_or("");
            let dc_ids = lookups
                .mb_artist_id_to_dc_ids
                .get(&aid)
                .map(Vec::as_slice)
                .unwrap_or(&[]);

            let wd = parse_uuid_bytes(&gid)
                .ok()
                .and_then(|u| lookups.wd_by_mb.get(&u))
                .or_else(|| dc_ids.iter().find_map(|d| lookups.wd_by_dc.get(d)));

            buf.clear();
            put_str(&mut buf, name);
            put_str(&mut buf, if sname != name { sname } else { "" });
            put_str(&mut buf, mb_artist_type_name(aty).unwrap_or(""));
            put_str(&mut buf, b_date.as_deref().unwrap_or(""));
            put_str(&mut buf, e_date.as_deref().unwrap_or(""));
            put_u8(&mut buf, u8::from(ended));
            put_str(&mut buf, area);
            put_u32(&mut buf, dc_ids.len() as u32);
            for &d in dc_ids {
                put_u32(&mut buf, d);
            }
            put_u32(&mut buf, wd.map_or(0, |w| w.qid));
            put_str(&mut buf, wd.and_then(|w| w.p18.as_deref()).unwrap_or(""));
            put_str(&mut buf, wd.and_then(|w| w.enwiki.as_deref()).unwrap_or(""));
            sink.push(&key, TAG_MB_HDR, &buf)
        },
    )?;

    // 3. Unlinked or ambiguously mapped credited/graphed Discogs artists (`discogs.artist`).
    pg.stream_copy(
        "people.dc_artist",
        "SELECT id, COALESCE(name, '') FROM discogs.artist WHERE id > 0",
        |row| {
            let dcid = row.req_u32(0, "discogs.artist")?;
            if lookups.resolve_discogs_artist_mb_gid(dcid).is_some() {
                return Ok(());
            }
            if !credited_dc_artists.contains(&dcid) && !is_special_purpose_discogs_artist(dcid) {
                return Ok(());
            }
            let name = strip_discogs_disambig(row.str_or_empty(1));
            let wd = lookups.wd_by_dc.get(&dcid);
            let key = format!("da:{dcid}");
            buf.clear();
            put_str(&mut buf, name);
            put_u32(&mut buf, wd.map_or(0, |w| w.qid));
            put_str(&mut buf, wd.and_then(|w| w.p18.as_deref()).unwrap_or(""));
            put_str(&mut buf, wd.and_then(|w| w.enwiki.as_deref()).unwrap_or(""));
            sink.push(&key, TAG_DC_HDR, &buf)
        },
    )?;
    drop(credited_dc_artists);

    // 4. Allowlisted MB artist URLs (`mb.l_artist_url`).
    let mut url_filter_counts = UrlFilterCounts::default();
    pg.stream_copy(
        "people.mb_artist_urls",
        "SELECT a.gid::text, l.link_type, u.url \
         FROM mb.l_artist_url lau \
         JOIN mb.artist a ON a.id = lau.entity0 \
         JOIN mb.link l ON l.id = lau.link \
         JOIN mb.url u ON u.id = lau.entity1 \
         WHERE l.link_type IN (180, 183, 352, 718, 283, 179)",
        |row| {
            let agid = row.req_str(0, "l_artist_url")?.to_ascii_lowercase();
            let lt = row.req_u32(1, "l_artist_url")?;
            let url = row.str_or_empty(2);
            if let Some(kind) = url_filter_counts.record(classify_mb_artist_url_detailed(lt, url)) {
                let key = format!("a:{agid}");
                buf.clear();
                put_str(&mut buf, kind);
                put_str(&mut buf, url);
                sink.push(&key, TAG_URL, &buf)?;
            }
            Ok(())
        },
    )?;

    // 5. MB Parquet artist tables (`artist_ipi`, `artist_isni`, `l_artist_artist`).
    if let Some(pdir) = mb_parquet_dir {
        stream_mb_parquet_people(pg, pdir, lookups, &mut sink, &mut buf)?;
    }

    sink.finish()?;

    // Assemble each of the 64 people buckets sequentially.
    let people_work = work_dir.join("ns_3_people");
    if people_work.exists() {
        fs::remove_dir_all(&people_work)
            .map_err(|e| CompilerError::io(people_work.display().to_string(), e))?;
    }
    fs::create_dir_all(&people_work)
        .map_err(|e| CompilerError::io(people_work.display().to_string(), e))?;

    let mut fin = StreamingShardFinalizer::new(
        NamespaceId::People,
        n_shards,
        depth,
        n_buckets,
        shards_per_bucket,
        people_work,
        zstd_level,
        None,
        None,
        CorpusCensus::default(),
    );

    let mut max_discography_untruncated = 0usize;
    let mut truncated_discography_lists = 0u64;

    for b in 0..n_buckets {
        let bucket_path = frags_dir.join(format!("b{b:03}.bin"));
        let base_sid = (b as u32) * shards_per_bucket;
        let mut by_shard: Vec<HashMap<String, PersonAcc>> =
            (0..shards_per_bucket).map(|_| HashMap::new()).collect();

        read_bucket_frags(&bucket_path, |sid, key, tag, payload| {
            let local = sid.saturating_sub(base_sid) as usize;
            if local >= by_shard.len() {
                return Ok(());
            }
            let acc = by_shard[local].entry(key.to_owned()).or_default();
            apply_person_frag(acc, tag, payload);
            Ok(())
        })?;
        let _ = fs::remove_file(&bucket_path);

        let mut bucket_census = CorpusCensus::default();
        let mut shards_out: Vec<Vec<(Vec<u8>, Vec<u8>)>> =
            Vec::with_capacity(shards_per_bucket as usize);

        for shard_map in by_shard {
            let mut recs = Vec::with_capacity(shard_map.len());
            for (key, acc) in shard_map {
                if !acc.has_header
                    && acc.n.is_empty()
                    && acc.dg.is_empty()
                    && acc.mc_roles.is_empty()
                    && acc.dc.is_empty()
                {
                    continue;
                }
                let fin_p = finalize_person_acc(&key, acc);
                observe_person_census(
                    &mut bucket_census,
                    &fin_p.record,
                    fin_p.dg_trunc,
                    fin_p.mc_trunc,
                    fin_p.dc_trunc,
                    fin_p.nv_trunc,
                    fin_p.urls_trunc,
                    &mut max_discography_untruncated,
                    &mut truncated_discography_lists,
                );
                let body = serde_json::to_vec(&fin_p.record)
                    .map_err(|e| CompilerError::Json(e.to_string()))?;
                recs.push((key.into_bytes(), body));
            }
            shards_out.push(recs);
        }

        if b == 0 {
            let samples = collect_samples_from_shards(&shards_out);
            let (dict, dict_meta) = train_namespace_dict(&samples, zstd_level, blob_store)?;
            fin.set_dict(dict, dict_meta);
        }
        fin.merge_census(&bucket_census);
        fin.process_bucket(b, shards_out, blob_store)?;
    }

    let _ = fs::remove_dir_all(&frags_dir);
    let (meta, stats, census) = fin.finish(out_dir, gen_id, t0)?;
    Ok(PeopleBuildOutput {
        meta,
        stats,
        census,
        max_discography_untruncated,
        truncated_discography_lists,
        url_filter_counts,
    })
}

fn stream_mb_parquet_people(
    pg: &PgClient,
    pdir: &Path,
    lookups: &SharedLookups,
    sink: &mut AppendFragSink,
    buf: &mut Vec<u8>,
) -> Result<(), CompilerError> {
    if parquet_has_table(pdir, "artist_ipi") {
        let files = resolve_parquet_files(pdir, "artist_ipi")?;
        for_each_parquet_row(&files, &["artist", "ipi"], |row| {
            if let (Some(aid), Some(ipi)) = (row_opt_i32(row, 0), row_opt_string(row, 1))
                && !ipi.is_empty()
                && let Some(agid_b) = lookups.mb_artist_id_to_gid.get(&aid)
            {
                let key = format!("a:{}", format_uuid_bytes(agid_b));
                buf.clear();
                put_str(&mut *buf, &ipi);
                sink.push(&key, TAG_IPI, buf)?;
            }
            Ok(())
        })?;
    }

    if parquet_has_table(pdir, "artist_isni") {
        let files = resolve_parquet_files(pdir, "artist_isni")?;
        for_each_parquet_row(&files, &["artist", "isni"], |row| {
            if let (Some(aid), Some(isni)) = (row_opt_i32(row, 0), row_opt_string(row, 1))
                && !isni.is_empty()
                && let Some(agid_b) = lookups.mb_artist_id_to_gid.get(&aid)
            {
                let key = format!("a:{}", format_uuid_bytes(agid_b));
                buf.clear();
                put_str(&mut *buf, &isni);
                sink.push(&key, TAG_ISNI, buf)?;
            }
            Ok(())
        })?;
    }

    if parquet_has_table(pdir, "l_artist_artist") {
        let files = resolve_parquet_files(pdir, "l_artist_artist")?;
        let mut needed_links: HashSet<i32> = HashSet::new();
        for_each_parquet_row(&files, &["link"], |row| {
            if let Some(lid) = row_opt_i32(row, 0) {
                needed_links.insert(lid);
            }
            Ok(())
        })?;

        let mut link_meta: HashMap<i32, (u32, Option<String>, Option<String>, bool)> =
            HashMap::with_capacity(needed_links.len());
        if !needed_links.is_empty() {
            pg.stream_copy(
                "people.mb_link_artist_artist",
                "SELECT id, link_type, COALESCE(begin_date_year, 0), COALESCE(end_date_year, 0), \
                        COALESCE(ended, false) \
                 FROM mb.link",
                |row| {
                    let lid = row.req_i32(0, "mb.link")?;
                    if needed_links.contains(&lid) {
                        let lt = row.req_u32(1, "mb.link")?;
                        let by = format_mb_date(row.opt_i32(2), None, None);
                        let ey = format_mb_date(row.opt_i32(3), None, None);
                        let ended = row.opt_bool(4).unwrap_or(false);
                        link_meta.insert(lid, (lt, by, ey, ended));
                    }
                    Ok(())
                },
            )?;
        }

        for_each_parquet_row(&files, &["entity0", "entity1", "link"], |row| {
            if let (Some(a0), Some(a1), Some(lid)) = (
                row_opt_i32(row, 0),
                row_opt_i32(row, 1),
                row_opt_i32(row, 2),
            ) && let (Some(b0), Some(b1), Some((lt, by, ey, ended))) = (
                lookups.mb_artist_id_to_gid.get(&a0),
                lookups.mb_artist_id_to_gid.get(&a1),
                link_meta.get(&lid),
            ) {
                let k0 = format!("a:{}", format_uuid_bytes(b0));
                let k1 = format!("a:{}", format_uuid_bytes(b1));
                buf.clear();
                put_str(&mut *buf, &k1);
                put_u32(&mut *buf, *lt);
                put_str(&mut *buf, "out");
                put_str(&mut *buf, by.as_deref().unwrap_or(""));
                put_str(&mut *buf, ey.as_deref().unwrap_or(""));
                put_u8(&mut *buf, u8::from(*ended));
                sink.push(&k0, TAG_REL_MB, buf)?;

                buf.clear();
                put_str(&mut *buf, &k0);
                put_u32(&mut *buf, *lt);
                put_str(&mut *buf, "in");
                put_str(&mut *buf, by.as_deref().unwrap_or(""));
                put_str(&mut *buf, ey.as_deref().unwrap_or(""));
                put_u8(&mut *buf, u8::from(*ended));
                sink.push(&k1, TAG_REL_MB, buf)?;
            }
            Ok(())
        })?;
    }

    Ok(())
}

/// Stream Discogs `artists.xml.gz` (EOF-drained `MultiGzDecoder`) and extract
/// IDs-only `dc_g` (`members`, `groups`, `aliases`) and `<namevariations>` (`nv`)
/// into the 64 people buckets.
fn stream_discogs_artist_graph(
    xml_gz_path: &Path,
    lookups: &SharedLookups,
    credited_dc_artists: &mut HashSet<u32>,
    sink: &mut AppendFragSink,
    buf: &mut Vec<u8>,
) -> Result<u64, CompilerError> {
    let mut count = 0u64;
    stream_discogs_artists_xml(xml_gz_path, |artist| {
        let has_graph =
            !artist.members.is_empty() || !artist.groups.is_empty() || !artist.aliases.is_empty();
        let has_nv = !artist.name_variations.is_empty();
        if !has_graph && !has_nv {
            return Ok(());
        }
        let key = if let Some(mb_b) = lookups.resolve_discogs_artist_mb_gid(artist.id) {
            format!("a:{}", format_uuid_bytes(&mb_b))
        } else {
            if has_graph {
                credited_dc_artists.insert(artist.id);
            }
            format!("da:{}", artist.id)
        };
        if has_graph {
            buf.clear();
            put_u32(buf, artist.members.len() as u32);
            for &m in &artist.members {
                put_u32(buf, m);
            }
            put_u32(buf, artist.groups.len() as u32);
            for &g in &artist.groups {
                put_u32(buf, g);
            }
            put_u32(buf, artist.aliases.len() as u32);
            for &a in &artist.aliases {
                put_u32(buf, a);
            }
            sink.push(&key, TAG_DC_GRAPH, buf)?;
            count += 1;
        }
        if has_nv {
            buf.clear();
            put_u32(buf, artist.name_variations.len() as u32);
            for nv in &artist.name_variations {
                put_str(buf, nv);
            }
            sink.push(&key, TAG_DC_NV, buf)?;
        }
        Ok(())
    })?;
    Ok(count)
}

fn apply_person_frag(acc: &mut PersonAcc, tag: u8, mut cur: &[u8]) {
    match tag {
        TAG_DG => {
            let Some(akey) = get_str(&mut cur) else {
                return;
            };
            let Some(title) = get_str(&mut cur) else {
                return;
            };
            let Some(year) = get_i32(&mut cur) else {
                return;
            };
            let Some(pt) = get_str(&mut cur) else { return };
            acc.dg
                .entry(akey.to_owned())
                .or_insert_with(|| (title.to_owned(), year, pt.to_owned()));
        }
        TAG_DC => {
            let Some(akey) = get_str(&mut cur) else {
                return;
            };
            let Some(title) = get_str(&mut cur) else {
                return;
            };
            let Some(year) = get_i32(&mut cur) else {
                return;
            };
            let Some(role) = get_str(&mut cur) else {
                return;
            };
            acc.dc
                .entry((akey.to_owned(), role.to_owned()))
                .or_insert_with(|| (title.to_owned(), year));
        }
        TAG_MB_HDR => {
            let Some(n) = get_str(&mut cur) else { return };
            let Some(sn) = get_str(&mut cur) else { return };
            let Some(ty) = get_str(&mut cur) else { return };
            let Some(b) = get_str(&mut cur) else { return };
            let Some(e) = get_str(&mut cur) else { return };
            let Some(ended) = get_u8(&mut cur) else {
                return;
            };
            let Some(ar) = get_str(&mut cur) else { return };
            let Some(ndc) = get_u32(&mut cur) else { return };
            for _ in 0..ndc {
                if let Some(d) = get_u32(&mut cur) {
                    acc.dc_ids.insert(d);
                }
            }
            let Some(qid) = get_u32(&mut cur) else { return };
            let Some(p18) = get_str(&mut cur) else { return };
            let Some(enwiki) = get_str(&mut cur) else {
                return;
            };

            acc.has_header = true;
            acc.n = n.to_owned();
            if !sn.is_empty() {
                acc.sn = Some(sn.to_owned());
            }
            if !ty.is_empty() {
                acc.ty = Some(ty.to_owned());
            }
            if !b.is_empty() || !e.is_empty() || ended != 0 {
                acc.ls = Some(LifeSpan {
                    b: (!b.is_empty()).then(|| b.to_owned()),
                    e: (!e.is_empty()).then(|| e.to_owned()),
                    ended: ended != 0,
                });
            }
            if !ar.is_empty() {
                acc.ar = Some(ar.to_owned());
            }
            if qid > 0 {
                acc.qid = Some(qid);
            }
            if !p18.is_empty() {
                acc.p18 = Some(Value::String(p18.to_owned()));
            }
            if !enwiki.is_empty() {
                acc.enwiki = Some(enwiki.to_owned());
            }
        }
        TAG_DC_HDR => {
            let Some(n) = get_str(&mut cur) else { return };
            let Some(qid) = get_u32(&mut cur) else { return };
            let Some(p18) = get_str(&mut cur) else { return };
            let Some(enwiki) = get_str(&mut cur) else {
                return;
            };
            acc.has_header = true;
            if acc.n.is_empty() {
                acc.n = n.to_owned();
            }
            if qid > 0 && acc.qid.is_none() {
                acc.qid = Some(qid);
            }
            if !p18.is_empty() && acc.p18.is_none() {
                acc.p18 = Some(Value::String(p18.to_owned()));
            }
            if !enwiki.is_empty() && acc.enwiki.is_none() {
                acc.enwiki = Some(enwiki.to_owned());
            }
        }
        TAG_URL => {
            let Some(k) = get_str(&mut cur) else { return };
            let Some(u) = get_str(&mut cur) else { return };
            acc.urls.insert((k.to_owned(), u.to_owned()));
        }
        TAG_IPI => {
            if let Some(v) = get_str(&mut cur) {
                acc.ipi.insert(v.to_owned());
            }
        }
        TAG_ISNI => {
            if let Some(v) = get_str(&mut cur) {
                acc.isni.insert(v.to_owned());
            }
        }
        TAG_REL_MB => {
            let Some(other) = get_str(&mut cur) else {
                return;
            };
            let Some(lt) = get_u32(&mut cur) else { return };
            let Some(dir) = get_str(&mut cur) else { return };
            let Some(b) = get_str(&mut cur) else { return };
            let Some(e) = get_str(&mut cur) else { return };
            let Some(ended) = get_u8(&mut cur) else {
                return;
            };
            acc.rel_mb.insert((
                other.to_owned(),
                lt,
                dir.to_owned(),
                (!b.is_empty()).then(|| b.to_owned()),
                (!e.is_empty()).then(|| e.to_owned()),
                ended != 0,
            ));
        }
        TAG_DC_GRAPH => {
            let Some(nm) = get_u32(&mut cur) else { return };
            for _ in 0..nm {
                if let Some(v) = get_u32(&mut cur) {
                    acc.dc_m.insert(v);
                }
            }
            let Some(ng) = get_u32(&mut cur) else { return };
            for _ in 0..ng {
                if let Some(v) = get_u32(&mut cur) {
                    acc.dc_g.insert(v);
                }
            }
            let Some(na) = get_u32(&mut cur) else { return };
            for _ in 0..na {
                if let Some(v) = get_u32(&mut cur) {
                    acc.dc_a.insert(v);
                }
            }
        }
        TAG_DC_NV => {
            let Some(nnv) = get_u32(&mut cur) else {
                return;
            };
            for _ in 0..nnv {
                if let Some(nv) = get_str(&mut cur)
                    && !nv.is_empty()
                {
                    acc.nv.insert(nv.to_owned());
                }
            }
        }
        TAG_MC_ROLE => {
            let (Some(akey), Some(title), Some(year), Some(role)) = (
                get_str(&mut cur),
                get_str(&mut cur),
                get_i32(&mut cur),
                get_str(&mut cur),
            ) else {
                return;
            };
            acc.mc_roles
                .entry((akey.to_owned(), role.to_owned()))
                .or_insert_with(|| (title.to_owned(), year));
        }
        _ => {}
    }
}

fn is_sentinel(key: &str) -> bool {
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

struct FinalizedPerson {
    record: PersonRecord,
    dg_trunc: bool,
    mc_trunc: bool,
    dc_trunc: bool,
    nv_trunc: bool,
    urls_trunc: bool,
}

fn finalize_person_acc(key: &str, acc: PersonAcc) -> FinalizedPerson {
    let special_purpose = is_sentinel(key);

    let mut urls: Vec<UrlEntry> = acc
        .urls
        .into_iter()
        .map(|(k, u)| UrlEntry { k, u })
        .collect();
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

    let dc_graph = DiscogsArtistGraph {
        m: acc.dc_m.into_iter().collect(),
        g: acc.dc_g.into_iter().collect(),
        a: acc.dc_a.into_iter().collect(),
    };
    let dc_g = (!dc_graph.is_empty()).then_some(dc_graph);

    let rel_mb: Vec<Value> = acc
        .rel_mb
        .into_iter()
        .map(|(id, lt, dir, b, e, ended)| {
            let mut obj = serde_json::Map::new();
            obj.insert("id".into(), Value::String(id));
            obj.insert("lt".into(), json!(lt));
            obj.insert("dir".into(), Value::String(dir));
            if let Some(bv) = b {
                obj.insert("b".into(), Value::String(bv));
            }
            if let Some(ev) = e {
                obj.insert("e".into(), Value::String(ev));
            }
            if ended {
                obj.insert("ended".into(), Value::Bool(true));
            }
            Value::Object(obj)
        })
        .collect();

    let mut nv: Vec<String> = acc.nv.into_iter().collect();
    let nv_trunc = nv.len() > MAX_CREDITS_EMIT;
    if nv_trunc {
        nv.truncate(MAX_CREDITS_EMIT);
    }

    if special_purpose {
        let record = PersonRecord {
            n: acc.n,
            sn: acc.sn,
            ty: acc.ty,
            ls: acc.ls,
            ar: acc.ar,
            dc_ids: acc.dc_ids.into_iter().collect(),
            nv,
            qid: acc.qid,
            isni: acc.isni.into_iter().collect(),
            ipi: acc.ipi.into_iter().collect(),
            enwiki: acc.enwiki,
            p18: acc.p18,
            urls,
            rel_mb,
            dc_g,
            dg: Vec::new(),
            mc: Vec::new(),
            dc: Vec::new(),
            special_purpose: true,
            truncated: urls_trunc || nv_trunc,
        };
        return FinalizedPerson {
            record,
            dg_trunc: false,
            mc_trunc: false,
            dc_trunc: false,
            nv_trunc,
            urls_trunc,
        };
    }

    // Sort discography & credits deterministically (newest year first, then id).
    let mut dg_rows: Vec<(String, String, i32, String)> = acc
        .dg
        .into_iter()
        .map(|(id, (t, y, pt))| (id, t, y, pt))
        .collect();
    dg_rows.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    let dg_trunc = dg_rows.len() > MAX_CREDITS_EMIT;
    if dg_trunc {
        dg_rows.truncate(MAX_CREDITS_EMIT);
    }
    let dg: Vec<Value> = dg_rows
        .into_iter()
        .map(|(id, t, y, pt)| {
            let mut obj = serde_json::Map::new();
            obj.insert("id".into(), Value::String(id));
            obj.insert("t".into(), Value::String(t));
            if y > 0 {
                obj.insert("y".into(), json!(y));
            }
            if !pt.is_empty() {
                obj.insert("pt".into(), Value::String(pt));
            }
            Value::Object(obj)
        })
        .collect();

    let mut role_rows: Vec<(String, String, String, i32)> = acc
        .mc_roles
        .into_iter()
        .map(|((id, r), (t, y))| (id, r, t, y))
        .collect();
    role_rows.sort_by(|a, b| {
        b.3.cmp(&a.3)
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.1.cmp(&b.1))
    });
    let mc_trunc = role_rows.len() > MAX_CREDITS_EMIT;
    if mc_trunc {
        role_rows.truncate(MAX_CREDITS_EMIT);
    }
    let mc: Vec<Value> = role_rows
        .into_iter()
        .map(|(id, r, t, y)| {
            let mut obj = serde_json::Map::new();
            obj.insert("id".into(), Value::String(id));
            obj.insert("t".into(), Value::String(t));
            if y > 0 {
                obj.insert("y".into(), json!(y));
            }
            obj.insert("r".into(), Value::String(r));
            Value::Object(obj)
        })
        .collect();

    let mut dc_rows: Vec<(String, String, String, i32)> = acc
        .dc
        .into_iter()
        .map(|((id, r), (t, y))| (id, r, t, y))
        .collect();
    dc_rows.sort_by(|a, b| {
        b.3.cmp(&a.3)
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.1.cmp(&b.1))
    });
    let dc_trunc = dc_rows.len() > MAX_CREDITS_EMIT;
    if dc_trunc {
        dc_rows.truncate(MAX_CREDITS_EMIT);
    }
    let dc: Vec<Value> = dc_rows
        .into_iter()
        .map(|(id, r, t, y)| {
            let mut obj = serde_json::Map::new();
            obj.insert("id".into(), Value::String(id));
            obj.insert("t".into(), Value::String(t));
            if y > 0 {
                obj.insert("y".into(), json!(y));
            }
            obj.insert("r".into(), Value::String(r));
            Value::Object(obj)
        })
        .collect();

    let truncated = dg_trunc || mc_trunc || dc_trunc || urls_trunc || nv_trunc;
    let record = PersonRecord {
        n: acc.n,
        sn: acc.sn,
        ty: acc.ty,
        ls: acc.ls,
        ar: acc.ar,
        dc_ids: acc.dc_ids.into_iter().collect(),
        nv,
        qid: acc.qid,
        isni: acc.isni.into_iter().collect(),
        ipi: acc.ipi.into_iter().collect(),
        enwiki: acc.enwiki,
        p18: acc.p18,
        urls,
        rel_mb,
        dc_g,
        dg,
        mc,
        dc,
        special_purpose: false,
        truncated,
    };
    FinalizedPerson {
        record,
        dg_trunc,
        mc_trunc,
        dc_trunc,
        nv_trunc,
        urls_trunc,
    }
}

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::time::Instant;

use atlas_format::caps::{CorpusCensus, MAX_TITLE_CANDIDATES_EMIT};
use atlas_format::dur_ds::format_uuid_bytes;
use atlas_format::manifest::NamespaceMeta;
use atlas_format::normalize::title_index_keys;
use atlas_format::records::{TitleCandidate, TitleRecord};
use atlas_format::registry::{NamespaceId, shard_id};

use crate::builders::derived_links::DerivedLinksMap;
use crate::census::{NamespaceStats, observe_title_census};
use crate::error::CompilerError;
use crate::helpers::{
    MB_FIRST_YEARS, album_source_priority, read_exact_or_clean_eof, strip_discogs_disambig,
};
use crate::lookups::SharedLookups;
use crate::pg::{PgClient, parse_pg_text_array, parse_pg_u32_array};
use crate::shard_writer::{BlobStore, StreamingShardFinalizer, super_bucket_count};

/// Compile `id/title` (`0x0008`, 16,384 shards) across MB release groups,
/// Discogs masters, and filtered unlinked Discogs standalones using the frozen
/// Unicode 16.0 `title_index_keys` normalization and `8,192` candidate cap.
#[allow(clippy::too_many_arguments)]
pub fn build_title(
    pg: &PgClient,
    lookups: &SharedLookups,
    derived_links: &DerivedLinksMap,
    eligible_standalone_rids: Option<&HashSet<u32>>,
    out_dir: &Path,
    work_dir: &Path,
    gen_id: &str,
    zstd_level: i32,
    blob_store: &BlobStore,
) -> Result<(NamespaceMeta, NamespaceStats, CorpusCensus), CompilerError> {
    let n_shards = NamespaceId::IdTitle.spec().default_n_shards;
    build_title_with_shards(
        pg,
        lookups,
        derived_links,
        eligible_standalone_rids,
        out_dir,
        work_dir,
        gen_id,
        zstd_level,
        blob_store,
        n_shards,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_title_with_shards(
    pg: &PgClient,
    lookups: &SharedLookups,
    derived_links: &DerivedLinksMap,
    eligible_standalone_rids: Option<&HashSet<u32>>,
    out_dir: &Path,
    work_dir: &Path,
    gen_id: &str,
    zstd_level: i32,
    blob_store: &BlobStore,
    n_shards: u32,
) -> Result<(NamespaceMeta, NamespaceStats, CorpusCensus), CompilerError> {
    let t0 = Instant::now();
    if !n_shards.is_power_of_two() || n_shards == 0 {
        return Err(CompilerError::InvalidArgs(format!(
            "n_shards must be a power of two, got {n_shards}"
        )));
    }
    let depth = n_shards.trailing_zeros() as u8;
    let n_buckets = super_bucket_count(n_shards).min(n_shards as usize);
    let shards_per_bucket = n_shards / (n_buckets as u32);

    let ns_work = work_dir.join("ns_8_id_title");
    if ns_work.exists() {
        fs::remove_dir_all(&ns_work)
            .map_err(|e| CompilerError::io(ns_work.display().to_string(), e))?;
    }
    fs::create_dir_all(&ns_work)
        .map_err(|e| CompilerError::io(ns_work.display().to_string(), e))?;

    let mut writers = Vec::with_capacity(n_buckets);
    for b in 0..n_buckets {
        let p = ns_work.join(format!("frag_b{b:03}.bin"));
        let f = File::create(&p).map_err(|e| CompilerError::io(p.display().to_string(), e))?;
        writers.push(BufWriter::with_capacity(256 * 1024, f));
    }

    let emit_album = |writers: &mut [BufWriter<File>],
                      artist: &str,
                      title: &str,
                      akey: &str,
                      year: i32,
                      ed_count: u32,
                      tcs: &[u32]|
     -> Result<(), CompilerError> {
        let keys = title_index_keys(artist, title);
        for key in keys {
            let sid = shard_id(&key, n_shards)?;
            let b = (sid / shards_per_bucket) as usize;
            let w = &mut writers[b];
            let err_path = || {
                ns_work
                    .join(format!("frag_b{b:03}.bin"))
                    .display()
                    .to_string()
            };
            w.write_all(&sid.to_le_bytes())
                .map_err(|e| CompilerError::io(err_path(), e))?;
            w.write_all(&(key.len() as u16).to_le_bytes())
                .map_err(|e| CompilerError::io(err_path(), e))?;
            w.write_all(&key)
                .map_err(|e| CompilerError::io(err_path(), e))?;
            w.write_all(&(akey.len() as u16).to_le_bytes())
                .map_err(|e| CompilerError::io(err_path(), e))?;
            w.write_all(akey.as_bytes())
                .map_err(|e| CompilerError::io(err_path(), e))?;
            w.write_all(&year.to_le_bytes())
                .map_err(|e| CompilerError::io(err_path(), e))?;
            w.write_all(&ed_count.to_le_bytes())
                .map_err(|e| CompilerError::io(err_path(), e))?;
            let tc_n = u16::try_from(tcs.len()).map_err(|_| {
                CompilerError::InvalidArgs(format!(
                    "title track-count len {} overflows u16",
                    tcs.len()
                ))
            })?;
            w.write_all(&tc_n.to_le_bytes())
                .map_err(|e| CompilerError::io(err_path(), e))?;
            for &tc in tcs {
                w.write_all(&tc.to_le_bytes())
                    .map_err(|e| CompilerError::io(err_path(), e))?;
            }
        }
        Ok(())
    };

    // 1. MusicBrainz release groups.
    pg.stream_copy(
        "id/title.mb_rg",
        &format!(
            "WITH rel_tc AS ( \
               SELECT release, sum(track_count)::int AS tc FROM mb.medium GROUP BY release \
             ), \
             rg_tc AS ( \
               SELECT r.release_group AS rg_id, count(*)::int AS ed_cnt, \
                      array_agg(DISTINCT m.tc) FILTER (WHERE m.tc > 0) AS tcs \
               FROM mb.release r \
               LEFT JOIN rel_tc m ON m.release = r.id \
               GROUP BY r.release_group \
             ) \
             SELECT rg.gid::text, ac.name, rg.name, \
                    COALESCE(t.tcs, '{{}}'), COALESCE(first.year, 0), COALESCE(t.ed_cnt, 0) \
             FROM mb.release_group rg \
             JOIN mb.artist_credit ac ON ac.id = rg.artist_credit \
             LEFT JOIN rg_tc t ON t.rg_id = rg.id \
             LEFT JOIN ({MB_FIRST_YEARS}) first ON first.rg_id = rg.id"
        ),
        |row| {
            let gid = row.req_str(0, "title_mb")?.to_ascii_lowercase();
            let artist = row.str_or_empty(1);
            let title = row.str_or_empty(2);
            let tcs = parse_pg_u32_array(row.str_or_empty(3));
            let year = row.opt_i32(4).unwrap_or(0);
            let ed_cnt = row.opt_u32(5).unwrap_or(0);
            let akey = format!("m:{gid}");
            emit_album(&mut writers, artist, title, &akey, year, ed_cnt, &tcs)
        },
    )?;

    // 2. Discogs masters (linked masters canonicalized to m:<rg>, unlinked -> dm:<mid>).
    pg.stream_copy(
        "id/title.dc_masters",
        "WITH m_tc AS ( \
           SELECT master_id, \
                  array_agg(DISTINCT track_count) FILTER (WHERE track_count > 0) AS tcs, \
                  min(year) FILTER (WHERE year > 0) AS yr, \
                  count(*)::int AS ed_cnt \
           FROM discogs.release \
           WHERE master_id IS NOT NULL \
           GROUP BY master_id \
         ) \
         SELECT m.id, \
                COALESCE(m.artist_names::text, '{}'), \
                COALESCE(m.title, ''), \
                COALESCE(t.tcs, '{}'), \
                COALESCE(NULLIF(m.year, 0), t.yr, 0), \
                COALESCE(t.ed_cnt, 1) \
         FROM discogs.master m \
         LEFT JOIN m_tc t ON t.master_id = m.id",
        |row| {
            let mid = row.req_u32(0, "title_dcm")?;
            let artists = join_discogs_artist_array(row.str_or_empty(1));
            let title = row.str_or_empty(2);
            let tcs = parse_pg_u32_array(row.str_or_empty(3));
            let year = row.opt_i32(4).unwrap_or(0);
            let ed_cnt = row.opt_u32(5).unwrap_or(1);
            let akey = if let Some(rg_bytes) = lookups.dc_master_to_rg_gid.get(&mid) {
                format!("m:{}", format_uuid_bytes(rg_bytes))
            } else if let Some(mb_key) = derived_links.dc_master_to_mb_key.get(&mid) {
                mb_key.clone()
            } else {
                format!("dm:{mid}")
            };
            emit_album(&mut writers, &artists, title, &akey, year, ed_cnt, &tcs)
        },
    )?;

    // 3. Filtered unlinked Discogs standalones (`track_count >= 4 || has_classed_credit`).
    pg.stream_copy(
        "id/title.dc_standalones",
        "SELECT r.id, \
                COALESCE(r.artist_names::text, '{}'), \
                COALESCE(r.title, ''), \
                COALESCE(r.track_count, 0), \
                COALESCE(r.year, 0) \
         FROM discogs.release r \
         WHERE r.master_id IS NULL \
           AND (r.track_count >= 4 \
                OR EXISTS (SELECT 1 FROM discogs.release_credit c WHERE c.release_id = r.id))",
        |row| {
            let rid = row.req_u32(0, "title_dcst")?;
            if lookups.dc_rel_to_mb_rel_id.contains_key(&rid) {
                return Ok(());
            }
            let artists = join_discogs_artist_array(row.str_or_empty(1));
            let title = row.str_or_empty(2);
            let tc = row.opt_u32(3).unwrap_or(0);
            let year = row.opt_i32(4).unwrap_or(0);
            let tcs = if tc > 0 { vec![tc] } else { Vec::new() };
            let akey = if let Some(mb_key) = derived_links.dc_rel_to_mb_key.get(&rid) {
                mb_key.clone()
            } else {
                let eligible = match eligible_standalone_rids {
                    Some(set) => set.contains(&rid),
                    None => lookups.is_eligible_standalone(rid, tc),
                };
                if !eligible {
                    return Ok(());
                }
                format!("dr:{rid}")
            };
            emit_album(&mut writers, &artists, title, &akey, year, 1, &tcs)
        },
    )?;

    for (b, w) in writers.iter_mut().enumerate() {
        let p = ns_work.join(format!("frag_b{b:03}.bin"));
        w.flush()
            .map_err(|e| CompilerError::io(p.display().to_string(), e))?;
    }
    drop(writers);

    let mut finalizer = StreamingShardFinalizer::new(
        NamespaceId::IdTitle,
        n_shards,
        depth,
        n_buckets,
        shards_per_bucket,
        ns_work.clone(),
        zstd_level,
        None,
        None,
        CorpusCensus::default(),
    );

    for b in 0..n_buckets {
        let frag_path = ns_work.join(format!("frag_b{b:03}.bin"));
        let frag_str = frag_path.display().to_string();
        let file = File::open(&frag_path).map_err(|e| CompilerError::io(&frag_str, e))?;
        let mut reader = BufReader::with_capacity(1 << 20, file);
        let base_sid = (b as u32) * shards_per_bucket;

        // Per-shard: key -> album_id -> (min_nonzero_year, max_ed_count, tc_set)
        type CandAcc = (Option<i32>, u32, BTreeSet<u32>);
        let mut shard_maps: Vec<HashMap<Vec<u8>, HashMap<String, CandAcc>>> =
            (0..shards_per_bucket).map(|_| HashMap::new()).collect();

        let mut hdr = [0u8; 6];
        let mut u16_buf = [0u8; 2];
        let mut meta_buf = [0u8; 10];
        let mut u32_buf = [0u8; 4];

        loop {
            if !read_exact_or_clean_eof(&mut reader, &mut hdr)
                .map_err(|e| CompilerError::io(&frag_str, e))?
            {
                break;
            }
            let sid = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
            let klen = u16::from_le_bytes([hdr[4], hdr[5]]) as usize;
            let mut key = vec![0u8; klen];
            reader
                .read_exact(&mut key)
                .map_err(|e| CompilerError::io(&frag_str, e))?;
            reader
                .read_exact(&mut u16_buf)
                .map_err(|e| CompilerError::io(&frag_str, e))?;
            let alen = u16::from_le_bytes(u16_buf) as usize;
            let mut abytes = vec![0u8; alen];
            reader
                .read_exact(&mut abytes)
                .map_err(|e| CompilerError::io(&frag_str, e))?;
            reader
                .read_exact(&mut meta_buf)
                .map_err(|e| CompilerError::io(&frag_str, e))?;
            let year = i32::from_le_bytes([meta_buf[0], meta_buf[1], meta_buf[2], meta_buf[3]]);
            let ed_cnt = u32::from_le_bytes([meta_buf[4], meta_buf[5], meta_buf[6], meta_buf[7]]);
            let tc_n = u16::from_le_bytes([meta_buf[8], meta_buf[9]]) as usize;

            let mut tcs = Vec::with_capacity(tc_n);
            for _ in 0..tc_n {
                reader
                    .read_exact(&mut u32_buf)
                    .map_err(|e| CompilerError::io(&frag_str, e))?;
                tcs.push(u32::from_le_bytes(u32_buf));
            }

            let local = sid.saturating_sub(base_sid) as usize;
            if local >= shard_maps.len() {
                continue;
            }
            let akey = String::from_utf8_lossy(&abytes).into_owned();
            let by_album = shard_maps[local].entry(key).or_default();
            let acc = by_album.entry(akey).or_default();
            if year > 0 {
                acc.0 = Some(match acc.0 {
                    Some(prev) => prev.min(year),
                    None => year,
                });
            }
            acc.1 = acc.1.max(ed_cnt);
            for tc in tcs {
                if tc > 0 {
                    acc.2.insert(tc);
                }
            }
        }
        drop(reader);
        let _ = fs::remove_file(&frag_path);

        let mut bucket_census = CorpusCensus::default();
        let mut shards_out: Vec<Vec<(Vec<u8>, Vec<u8>)>> =
            Vec::with_capacity(shards_per_bucket as usize);

        for map in shard_maps {
            let mut recs = Vec::with_capacity(map.len());
            for (key, by_album) in map {
                let mut rows: Vec<(u8, u32, TitleCandidate)> = by_album
                    .into_iter()
                    .map(|(id, (y, ed_cnt, tcs))| {
                        let prio = album_source_priority(&id);
                        (
                            prio,
                            ed_cnt,
                            TitleCandidate {
                                id,
                                y,
                                tc: tcs.into_iter().collect(),
                            },
                        )
                    })
                    .collect();
                rows.sort_by(|a, b| {
                    a.0.cmp(&b.0)
                        .then_with(|| b.1.cmp(&a.1))
                        .then_with(|| a.2.id.cmp(&b.2.id))
                });
                let truncated = rows.len() > MAX_TITLE_CANDIDATES_EMIT;
                if truncated {
                    rows.truncate(MAX_TITLE_CANDIDATES_EMIT);
                }
                let rec = TitleRecord {
                    c: rows.into_iter().map(|(_, _, c)| c).collect(),
                    truncated,
                };
                observe_title_census(&mut bucket_census, &rec);
                let body =
                    serde_json::to_vec(&rec).map_err(|e| CompilerError::Json(e.to_string()))?;
                recs.push((key, body));
            }
            shards_out.push(recs);
        }

        finalizer.merge_census(&bucket_census);
        finalizer.process_bucket(b, shards_out, blob_store)?;
    }

    finalizer.finish(out_dir, gen_id, t0)
}

fn join_discogs_artist_array(pg_array: &str) -> String {
    let parts = parse_pg_text_array(pg_array);
    if parts.is_empty() {
        return String::new();
    }
    parts
        .iter()
        .map(|p| strip_discogs_disambig(p))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::time::Instant;

use atlas_format::caps::CorpusCensus;
use atlas_format::dur_ds::format_uuid_bytes;
use atlas_format::manifest::NamespaceMeta;
use atlas_format::normalize::{barcode_title_hash, normalize_barcode};
use atlas_format::records::{BarcodeCandidate, BarcodeRecord};
use atlas_format::registry::{NamespaceId, shard_id};

use crate::builders::derived_links::DerivedLinksMap;
use crate::census::{NamespaceStats, observe_barcode_census};
use crate::error::CompilerError;
use crate::helpers::{album_source_priority, read_exact_or_clean_eof};
use crate::lookups::SharedLookups;
use crate::pg::PgClient;
use crate::shard_writer::{BlobStore, StreamingShardFinalizer, super_bucket_count};

/// Crowd barcodes linked to more than 50 distinct albums are excluded per spec.
const MAX_ALBUMS_PER_BARCODE: usize = 50;

/// Compile `id/barcode` (`0x0006`, 4,096 shards) from `mb.release` and
/// `discogs.release_identifier` (`id_type = 'Barcode'`), partitioned across 8
/// disk super-buckets to bound memory.
#[allow(clippy::too_many_arguments)]
pub fn build_barcode(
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
    let n_shards = NamespaceId::IdBarcode.spec().default_n_shards;
    build_barcode_with_shards(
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
pub fn build_barcode_with_shards(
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

    let ns_work = work_dir.join("ns_6_id_barcode");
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

    let write_frag = |writers: &mut [BufWriter<File>],
                      bc: &str,
                      akey: &str,
                      th: Option<&str>,
                      tc: u32|
     -> Result<(), CompilerError> {
        let sid = shard_id(bc.as_bytes(), n_shards)?;
        let b = (sid / shards_per_bucket) as usize;
        let w = &mut writers[b];
        let th_bytes = th.unwrap_or("").as_bytes();
        let err_path = || {
            ns_work
                .join(format!("frag_b{b:03}.bin"))
                .display()
                .to_string()
        };
        w.write_all(&sid.to_le_bytes())
            .map_err(|e| CompilerError::io(err_path(), e))?;
        w.write_all(&(bc.len() as u16).to_le_bytes())
            .map_err(|e| CompilerError::io(err_path(), e))?;
        w.write_all(bc.as_bytes())
            .map_err(|e| CompilerError::io(err_path(), e))?;
        w.write_all(&(akey.len() as u16).to_le_bytes())
            .map_err(|e| CompilerError::io(err_path(), e))?;
        w.write_all(akey.as_bytes())
            .map_err(|e| CompilerError::io(err_path(), e))?;
        w.write_all(&(th_bytes.len() as u8).to_le_bytes())
            .map_err(|e| CompilerError::io(err_path(), e))?;
        w.write_all(th_bytes)
            .map_err(|e| CompilerError::io(err_path(), e))?;
        w.write_all(&tc.to_le_bytes())
            .map_err(|e| CompilerError::io(err_path(), e))?;
        Ok(())
    };

    // 1. MusicBrainz release barcodes.
    pg.stream_copy(
        "id/barcode.mb",
        "WITH mb_tc AS ( \
           SELECT release, sum(track_count)::int AS tc FROM mb.medium GROUP BY release \
         ) \
         SELECT r.barcode, rg.gid::text, r.name, COALESCE(m.tc, 0) \
         FROM mb.release r \
         JOIN mb.release_group rg ON rg.id = r.release_group \
         LEFT JOIN mb_tc m ON m.release = r.id \
         WHERE r.barcode IS NOT NULL AND r.barcode <> ''",
        |row| {
            let raw_bc = row.str_or_empty(0);
            let Some(bc) = normalize_barcode(raw_bc) else {
                return Ok(());
            };
            let rg_gid = row.req_str(1, "mb_bc")?.to_ascii_lowercase();
            let title = row.str_or_empty(2);
            let tc = row.opt_u32(3).unwrap_or(0);
            let th = barcode_title_hash(title);
            let akey = format!("m:{rg_gid}");
            write_frag(&mut writers, &bc, &akey, th.as_deref(), tc)
        },
    )?;

    // 2. Discogs release_identifier barcodes (matching albums.rs/title.rs eligibility).
    pg.stream_copy(
        "id/barcode.discogs",
        "SELECT i.value, d.id, d.master_id, COALESCE(d.title, ''), COALESCE(d.track_count, 0) \
         FROM discogs.release_identifier i \
         JOIN discogs.release d ON d.id = i.release_id \
         WHERE i.id_type = 'Barcode' AND i.value IS NOT NULL AND i.value <> '' \
           AND (d.master_id IS NOT NULL \
                OR d.track_count >= 4 \
                OR EXISTS (SELECT 1 FROM discogs.release_credit c WHERE c.release_id = d.id))",
        |row| {
            let raw_bc = row.str_or_empty(0);
            let Some(bc) = normalize_barcode(raw_bc) else {
                return Ok(());
            };
            let dc_rid = row.req_u32(1, "dc_bc")?;
            // An edition leads to its own album, and not to its master's.
            let is_edition = !lookups.edition_rg_gids(dc_rid).is_empty();
            let master_id = row.opt_u32(2).filter(|_| !is_edition);
            let title = row.str_or_empty(3);
            let tc = row.opt_u32(4).unwrap_or(0);
            let akey = if let Some(mid) = master_id {
                if let Some(rg_bytes) = lookups.dc_master_to_rg_gid.get(&mid) {
                    format!("m:{}", format_uuid_bytes(rg_bytes))
                } else if let Some(mb_key) = derived_links.dc_master_to_mb_key.get(&mid) {
                    mb_key.clone()
                } else {
                    format!("dm:{mid}")
                }
            } else if let Some(rg_bytes) = lookups.dc_rel_to_rg_gid(dc_rid) {
                format!("m:{}", format_uuid_bytes(&rg_bytes))
            } else if let Some(mb_key) = derived_links.dc_rel_to_mb_key.get(&dc_rid) {
                mb_key.clone()
            } else if lookups.dc_rel_to_mb_rel_id.contains_key(&dc_rid) {
                return Ok(());
            } else {
                let eligible = match eligible_standalone_rids {
                    Some(set) => set.contains(&dc_rid),
                    None => lookups.is_eligible_standalone(dc_rid, tc),
                };
                if !eligible {
                    return Ok(());
                }
                format!("dr:{dc_rid}")
            };
            let th = barcode_title_hash(title);
            write_frag(&mut writers, &bc, &akey, th.as_deref(), tc)
        },
    )?;

    for (b, w) in writers.iter_mut().enumerate() {
        let p = ns_work.join(format!("frag_b{b:03}.bin"));
        w.flush()
            .map_err(|e| CompilerError::io(p.display().to_string(), e))?;
    }
    drop(writers);

    let mut finalizer = StreamingShardFinalizer::new(
        NamespaceId::IdBarcode,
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

        // Per-shard: barcode -> album_id -> (tc_set, optional th)
        type AlbumAcc = (BTreeSet<u32>, Option<String>);
        let mut shard_maps: Vec<HashMap<String, BTreeMap<String, AlbumAcc>>> =
            (0..shards_per_bucket).map(|_| HashMap::new()).collect();

        let mut hdr = [0u8; 6];
        let mut u16_buf = [0u8; 2];
        let mut u8_buf = [0u8; 1];
        let mut u32_buf = [0u8; 4];

        loop {
            if !read_exact_or_clean_eof(&mut reader, &mut hdr)
                .map_err(|e| CompilerError::io(&frag_str, e))?
            {
                break;
            }
            let sid = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
            let bc_len = u16::from_le_bytes([hdr[4], hdr[5]]) as usize;
            let mut bc_bytes = vec![0u8; bc_len];
            reader
                .read_exact(&mut bc_bytes)
                .map_err(|e| CompilerError::io(&frag_str, e))?;
            reader
                .read_exact(&mut u16_buf)
                .map_err(|e| CompilerError::io(&frag_str, e))?;
            let ak_len = u16::from_le_bytes(u16_buf) as usize;
            let mut ak_bytes = vec![0u8; ak_len];
            reader
                .read_exact(&mut ak_bytes)
                .map_err(|e| CompilerError::io(&frag_str, e))?;
            reader
                .read_exact(&mut u8_buf)
                .map_err(|e| CompilerError::io(&frag_str, e))?;
            let th_len = u8_buf[0] as usize;
            let mut th_bytes = vec![0u8; th_len];
            reader
                .read_exact(&mut th_bytes)
                .map_err(|e| CompilerError::io(&frag_str, e))?;
            reader
                .read_exact(&mut u32_buf)
                .map_err(|e| CompilerError::io(&frag_str, e))?;
            let tc = u32::from_le_bytes(u32_buf);

            let local = sid.saturating_sub(base_sid) as usize;
            if local >= shard_maps.len() {
                continue;
            }
            let bc = String::from_utf8_lossy(&bc_bytes).into_owned();
            let akey = String::from_utf8_lossy(&ak_bytes).into_owned();
            let th = if th_bytes.is_empty() {
                None
            } else {
                Some(String::from_utf8_lossy(&th_bytes).into_owned())
            };

            let by_album = shard_maps[local].entry(bc).or_default();
            let entry = by_album.entry(akey).or_default();
            if tc > 0 {
                entry.0.insert(tc);
            }
            if let Some(h) = th {
                match &entry.1 {
                    None => entry.1 = Some(h),
                    Some(prev) if h < *prev => entry.1 = Some(h),
                    _ => {}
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
            for (bc, by_album) in map {
                if by_album.is_empty() || by_album.len() > MAX_ALBUMS_PER_BARCODE {
                    continue;
                }
                let mut cands: Vec<BarcodeCandidate> = by_album
                    .into_iter()
                    .map(|(id, (tcs, th))| BarcodeCandidate {
                        id,
                        tc: tcs.into_iter().collect(),
                        th,
                    })
                    .collect();
                cands.sort_by(|a, b| {
                    album_source_priority(&a.id)
                        .cmp(&album_source_priority(&b.id))
                        .then_with(|| a.id.cmp(&b.id))
                });
                let rec = BarcodeRecord { c: cands };
                observe_barcode_census(&mut bucket_census, &rec);
                let body =
                    serde_json::to_vec(&rec).map_err(|e| CompilerError::Json(e.to_string()))?;
                recs.push((bc.into_bytes(), body));
            }
            shards_out.push(recs);
        }

        finalizer.merge_census(&bucket_census);
        finalizer.process_bucket(b, shards_out, blob_store)?;
    }

    finalizer.finish(out_dir, gen_id, t0)
}

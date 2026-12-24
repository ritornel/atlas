use std::collections::HashMap;
use std::path::Path;

use atlas_format::caps::CorpusCensus;
use atlas_format::manifest::NamespaceMeta;
use atlas_format::normalize::decode_discid;
use atlas_format::records::{DiscIdCandidate, DiscIdRecord};
use atlas_format::registry::NamespaceId;

use crate::census::{NamespaceStats, observe_discid_census};
use crate::error::CompilerError;
use crate::parquet_io::{for_each_parquet_row, resolve_parquet_files, row_opt_i32, row_opt_string};
use crate::pg::PgClient;
use crate::shard_writer::{BlobStore, NamespacePartitioner};

/// Compile `id/discid` (`0x0004`, 4,096 shards) from `cdtoc` + `medium_cdtoc`
/// Parquet tables joined with PostgreSQL `mb.medium`/`mb.release`/`mb.release_group`.
pub fn build_discid(
    pg: &PgClient,
    id_inputs_dir: &Path,
    out_dir: &Path,
    work_dir: &Path,
    gen_id: &str,
    zstd_level: i32,
    blob_store: &BlobStore,
) -> Result<(NamespaceMeta, NamespaceStats, CorpusCensus), CompilerError> {
    let cdtoc_files = resolve_parquet_files(id_inputs_dir, "cdtoc")?;
    let mut cdtoc_map: HashMap<i32, [u8; 20]> = HashMap::with_capacity(1_300_000);
    for_each_parquet_row(&cdtoc_files, &["id", "discid"], |row| {
        if let (Some(id), Some(did)) = (row_opt_i32(row, 0), row_opt_string(row, 1))
            && let Ok(key20) = decode_discid(did.trim())
        {
            cdtoc_map.insert(id, key20);
        }
        Ok(())
    })?;

    let mc_files = resolve_parquet_files(id_inputs_dir, "medium_cdtoc")?;
    let mut med_to_keys: HashMap<i32, Vec<[u8; 20]>> = HashMap::with_capacity(1_200_000);
    for_each_parquet_row(&mc_files, &["medium", "cdtoc"], |row| {
        if let (Some(med), Some(cid)) = (row_opt_i32(row, 0), row_opt_i32(row, 1))
            && let Some(&key20) = cdtoc_map.get(&cid)
        {
            med_to_keys.entry(med).or_default().push(key20);
        }
        Ok(())
    })?;
    drop(cdtoc_map);

    let mut by_discid: HashMap<[u8; 20], Vec<DiscIdCandidate>> = HashMap::with_capacity(1_250_000);
    pg.stream_copy(
        "id/discid.mb_medium",
        "SELECT m.id, rg.gid::text, r.gid::text, \
                COALESCE(m.position, 1), COALESCE(m.track_count, 0) \
         FROM mb.medium m \
         JOIN mb.release r ON r.id = m.release \
         JOIN mb.release_group rg ON rg.id = r.release_group",
        |row| {
            let mid = row.req_i32(0, "mb.medium")?;
            let Some(keys) = med_to_keys.get(&mid) else {
                return Ok(());
            };
            let rg = row.req_str(1, "mb.medium")?.to_ascii_lowercase();
            let r = row.req_str(2, "mb.medium")?.to_ascii_lowercase();
            let mp = row.opt_u32(3).unwrap_or(1);
            let tc = row.opt_u32(4).unwrap_or(0);
            for &key20 in keys {
                by_discid.entry(key20).or_default().push(DiscIdCandidate {
                    rg: rg.clone(),
                    r: r.clone(),
                    mp,
                    tc,
                });
            }
            Ok(())
        },
    )?;
    drop(med_to_keys);

    let mut part = NamespacePartitioner::create(NamespaceId::IdDiscId, work_dir, None)?;
    let mut census = CorpusCensus::default();

    for (key20, mut cands) in by_discid {
        cands.sort_by(|a, b| {
            a.rg.cmp(&b.rg)
                .then_with(|| a.r.cmp(&b.r))
                .then_with(|| a.mp.cmp(&b.mp))
                .then_with(|| a.tc.cmp(&b.tc))
        });
        cands.dedup();
        let rec = DiscIdRecord { c: cands };
        observe_discid_census(&mut census, &rec);
        let body = serde_json::to_vec(&rec).map_err(|e| CompilerError::Json(e.to_string()))?;
        part.push(&key20, &body)?;
    }

    part.finalize(out_dir, gen_id, zstd_level, blob_store, census)
}

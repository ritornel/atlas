use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::time::Instant;

use atlas_format::caps::CorpusCensus;
use atlas_format::codec::compress_shard;
use atlas_format::dur_ds::{
    DUR_CELL_KEY_LEN, DurCellKey, DurEntry, encode_dur_cell, ms_to_ds, parse_uuid_bytes,
};
use atlas_format::manifest::NamespaceMeta;
use atlas_format::registry::{NamespaceId, shard_id};
use atlas_format::shard::{RecordKind, ShardRecord, encode_sorted_records};
use rayon::prelude::*;

use crate::census::{DurDsTelemetry, NamespaceStats};
use crate::error::CompilerError;
use crate::helpers::read_exact_or_clean_eof;
use crate::pg::{PgClient, parse_pg_complete_i64_array};
use crate::shard_writer::{BlobStore, StreamingShardFinalizer, super_bucket_count};

/// Compile binary `id/dur_ds` (`0x0007`, 8,192 shards) from PostgreSQL
/// `mb.medium_sig` joined with `mb.medium` and `mb.release` (widened `u16`
/// track count `3..=65535`; `tc == 3` is strictly candidate-only).
///
/// Also records exact `tc == 3` cell count, entry count, max cell occupancy,
/// raw bytes, and `zstd` wire byte delta versus a `tc >= 4` baseline.
pub fn build_dur_ds(
    pg: &PgClient,
    out_dir: &Path,
    work_dir: &Path,
    gen_id: &str,
    zstd_level: i32,
    blob_store: &BlobStore,
) -> Result<(NamespaceMeta, NamespaceStats, CorpusCensus, DurDsTelemetry), CompilerError> {
    let t0 = Instant::now();
    let spec = NamespaceId::IdDurDs.spec();
    let n_shards = spec.default_n_shards;
    let depth = spec.default_depth;
    let n_buckets = super_bucket_count(n_shards);
    let shards_per_bucket = n_shards / (n_buckets as u32);

    let ns_work = work_dir.join("ns_7_id_dur_ds");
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

    pg.stream_copy(
        "id/dur_ds.medium_sig",
        "SELECT rg.gid::text, r.gid::text, COALESCE(m.position, 1), s.track_count, s.durations_ms \
         FROM mb.medium_sig s \
         JOIN mb.medium m ON m.id = s.medium_id \
         JOIN mb.release r ON r.id = s.release_id \
         JOIN mb.release_group rg ON rg.id = r.release_group \
         WHERE s.track_count >= 3 AND s.durations_ms IS NOT NULL",
        |row| {
            let rg_s = row.req_str(0, "dur_ds")?.to_ascii_lowercase();
            let rel_s = row.req_str(1, "dur_ds")?.to_ascii_lowercase();
            let Some(mpos_u32) = row.opt_u32(2) else {
                return Ok(());
            };
            if mpos_u32 == 0 || mpos_u32 > u32::from(u16::MAX) {
                return Ok(());
            }
            let mpos = mpos_u32 as u16;
            let Some(declared_tc) = row.opt_u32(3).map(|v| v as usize) else {
                return Ok(());
            };
            let durs_raw = row.str_or_empty(4);
            let Some(durs_ms) = parse_pg_complete_i64_array(durs_raw) else {
                return Ok(());
            };
            if durs_ms.len() != declared_tc
                || durs_ms.len() < 3
                || durs_ms.len() > usize::from(u16::MAX)
            {
                return Ok(());
            }
            let Ok(rg_uuid) = parse_uuid_bytes(&rg_s) else {
                return Ok(());
            };
            let Ok(rel_uuid) = parse_uuid_bytes(&rel_s) else {
                return Ok(());
            };
            let durs_ds: Vec<u16> = durs_ms.iter().map(|&ms| ms_to_ds(ms as u64)).collect();
            let key = DurCellKey::from_durs_ds(&durs_ds)?;
            let key_bytes = key.to_bytes();
            let sid = shard_id(&key_bytes, n_shards)?;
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
            w.write_all(&key_bytes)
                .map_err(|e| CompilerError::io(err_path(), e))?;
            w.write_all(&rg_uuid)
                .map_err(|e| CompilerError::io(err_path(), e))?;
            w.write_all(&rel_uuid)
                .map_err(|e| CompilerError::io(err_path(), e))?;
            w.write_all(&mpos.to_le_bytes())
                .map_err(|e| CompilerError::io(err_path(), e))?;
            for d in &durs_ds {
                w.write_all(&d.to_le_bytes())
                    .map_err(|e| CompilerError::io(err_path(), e))?;
            }
            Ok(())
        },
    )?;

    for (b, w) in writers.iter_mut().enumerate() {
        let p = ns_work.join(format!("frag_b{b:03}.bin"));
        w.flush()
            .map_err(|e| CompilerError::io(p.display().to_string(), e))?;
    }
    drop(writers);

    let mut finalizer = StreamingShardFinalizer::new(
        NamespaceId::IdDurDs,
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
    let mut telemetry = DurDsTelemetry::default();
    let mut tc4_wire_total = 0u64;
    let mut all_wire_total = 0u64;

    for b in 0..n_buckets {
        let frag_path = ns_work.join(format!("frag_b{b:03}.bin"));
        let frag_str = frag_path.display().to_string();
        let file = File::open(&frag_path).map_err(|e| CompilerError::io(&frag_str, e))?;
        let mut reader = BufReader::with_capacity(1 << 20, file);
        let base_sid = (b as u32) * shards_per_bucket;

        let mut shard_cells: Vec<HashMap<[u8; DUR_CELL_KEY_LEN], Vec<DurEntry>>> =
            (0..shards_per_bucket).map(|_| HashMap::new()).collect();

        let mut fixed = [0u8; 4 + DUR_CELL_KEY_LEN + 16 + 16 + 2];
        loop {
            if !read_exact_or_clean_eof(&mut reader, &mut fixed)
                .map_err(|e| CompilerError::io(&frag_str, e))?
            {
                break;
            }
            let sid = u32::from_le_bytes([fixed[0], fixed[1], fixed[2], fixed[3]]);
            let mut key_bytes = [0u8; DUR_CELL_KEY_LEN];
            key_bytes.copy_from_slice(&fixed[4..14]);
            let tc = u16::from_le_bytes([key_bytes[0], key_bytes[1]]);

            let mut rg_uuid = [0u8; 16];
            rg_uuid.copy_from_slice(&fixed[14..30]);
            let mut rel_uuid = [0u8; 16];
            rel_uuid.copy_from_slice(&fixed[30..46]);
            let medium_pos = u16::from_le_bytes([fixed[46], fixed[47]]);

            let mut dur_buf = vec![0u8; usize::from(tc) * 2];
            reader
                .read_exact(&mut dur_buf)
                .map_err(|e| CompilerError::io(&frag_str, e))?;
            let (pairs, _) = dur_buf.as_chunks();
            let durs_ds = pairs.iter().map(|&pair| u16::from_le_bytes(pair)).collect();

            let local = sid.saturating_sub(base_sid) as usize;
            if local < shard_cells.len() {
                shard_cells[local]
                    .entry(key_bytes)
                    .or_default()
                    .push(DurEntry {
                        rg_uuid,
                        rel_uuid,
                        medium_pos,
                        durs_ds,
                    });
            }
        }
        drop(reader);
        let _ = fs::remove_file(&frag_path);

        let mut bucket_census = CorpusCensus::default();
        let mut shards_out: Vec<Vec<(Vec<u8>, Vec<u8>)>> =
            Vec::with_capacity(shards_per_bucket as usize);

        for cell_map in shard_cells {
            let mut recs = Vec::with_capacity(cell_map.len());
            for (key_bytes, entries) in cell_map {
                let tc = u16::from_le_bytes([key_bytes[0], key_bytes[1]]);
                let (body, truncated) = encode_dur_cell(tc, entries)?;
                let emitted_len = usize::from(u16::from_le_bytes([body[0], body[1]]));
                let cell_raw = (DUR_CELL_KEY_LEN + body.len()) as u64;
                if tc == 3 {
                    telemetry.tc3_cell_count += 1;
                    telemetry.tc3_entry_count += emitted_len as u64;
                    telemetry.tc3_max_cell_occupancy =
                        telemetry.tc3_max_cell_occupancy.max(emitted_len);
                    telemetry.tc3_raw_bytes += cell_raw;
                } else {
                    telemetry.tc4_plus_cell_count += 1;
                    telemetry.tc4_plus_entry_count += emitted_len as u64;
                    telemetry.tc4_plus_raw_bytes += cell_raw;
                }

                if truncated {
                    bucket_census.truncated_dur_cells =
                        bucket_census.truncated_dur_cells.saturating_add(1);
                } else {
                    bucket_census.max_dur_cell_entries_untruncated = bucket_census
                        .max_dur_cell_entries_untruncated
                        .max(emitted_len);
                }
                recs.push((key_bytes.to_vec(), body));
            }
            shards_out.push(recs);
        }

        // Measure exact per-shard `zstd` wire delta of including `tc == 3` cells.
        let wire_pairs: Vec<Result<(u64, u64), CompilerError>> = shards_out
            .par_iter()
            .enumerate()
            .map(|(local_idx, recs)| {
                let sid = base_sid + local_idx as u32;
                let has_tc3 = recs
                    .iter()
                    .any(|(k, _)| k.len() >= 2 && u16::from_le_bytes([k[0], k[1]]) == 3);
                if !has_tc3 {
                    return Ok((0, 0));
                }
                let mut all_sorted: Vec<(&[u8], &[u8])> = recs
                    .iter()
                    .map(|(k, v)| (k.as_slice(), v.as_slice()))
                    .collect();
                all_sorted.sort_by(|a, b| a.0.cmp(b.0));

                let all_wire = compress_dur_records(&all_sorted, sid, n_shards, zstd_level)?;
                let tc4_only: Vec<(&[u8], &[u8])> = all_sorted
                    .into_iter()
                    .filter(|(k, _)| k.len() >= 2 && u16::from_le_bytes([k[0], k[1]]) >= 4)
                    .collect();
                let tc4_wire = compress_dur_records(&tc4_only, sid, n_shards, zstd_level)?;
                Ok((all_wire, tc4_wire))
            })
            .collect();
        for pair_res in wire_pairs {
            let (aw, w4) = pair_res?;
            all_wire_total = all_wire_total.saturating_add(aw);
            tc4_wire_total = tc4_wire_total.saturating_add(w4);
        }

        finalizer.merge_census(&bucket_census);
        finalizer.process_bucket(b, shards_out, blob_store)?;
    }

    telemetry.tc3_wire_bytes_delta = all_wire_total as i64 - tc4_wire_total as i64;
    let (meta, stats, census) = finalizer.finish(out_dir, gen_id, t0)?;
    Ok((meta, stats, census, telemetry))
}

fn compress_dur_records(
    recs: &[(&[u8], &[u8])],
    sid: u32,
    n_shards: u32,
    zstd_level: i32,
) -> Result<u64, CompilerError> {
    let shard_recs: Vec<ShardRecord<'_>> = recs
        .iter()
        .map(|(k, b)| ShardRecord {
            key: k,
            kind: RecordKind::Inline,
            body: b,
        })
        .collect();
    let raw = encode_sorted_records(shard_recs, Some((sid, n_shards)))?;
    let comp = compress_shard(&raw, zstd_level, None)?;
    Ok(comp.len() as u64)
}

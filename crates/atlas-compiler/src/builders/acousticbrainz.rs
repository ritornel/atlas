//! Builder for `layer2/acousticbrainz` (`0x0011`, 4,096 shards).
//!
//! Note: `--acousticbrainz-rows` reads the pre-packed `offset == 0`
//! `ab_core_rows_27b.bin.zst` archive, which has one submission of each recording
//! (`scripts/pack-acousticbrainz.py`). When `recording_gid_redirect` (or duplicate
//! input rows) maps multiple rows onto the same canonical recording MBID, those
//! collisions are aggregated deterministically (median BPM/scalars, modal
//! key/scale, `n_sub = Some(count)` when `> 1`) before shard serialization.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Write};
use std::path::Path;
use std::time::Instant;

use atlas_format::caps::CorpusCensus;
use atlas_format::dur_ds::{format_uuid_bytes, parse_uuid_bytes};
use atlas_format::manifest::NamespaceMeta;
use atlas_format::records::AcousticBrainzRecord;
use atlas_format::registry::{NamespaceId, shard_id};

use crate::census::{NamespaceStats, observe_acousticbrainz_census};
use crate::error::CompilerError;
use crate::helpers::read_exact_or_clean_eof;
use crate::parquet_io::{
    for_each_parquet_row, parquet_has_table, resolve_parquet_files, row_opt_i32, row_opt_string,
};
use crate::pg::PgClient;
use crate::shard_writer::{BlobStore, StreamingShardFinalizer, super_bucket_count};

const AB_ROW_BYTES: usize = 27;
const AB_PAYLOAD_BYTES: usize = 11;
const AB_FRAG_BYTES: usize = 4 + AB_ROW_BYTES;

const KEY_NAMES: [&str; 12] = [
    "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
];

/// Decode one 27-byte `<16sHBhHHH` AcousticBrainz row into `(mbid_bytes, record)`.
pub fn decode_ab_row_27b(buf: &[u8; AB_ROW_BYTES]) -> ([u8; 16], AcousticBrainzRecord) {
    let mut mbid = [0u8; 16];
    mbid.copy_from_slice(&buf[0..16]);
    let mut payload = [0u8; AB_PAYLOAD_BYTES];
    payload.copy_from_slice(&buf[16..27]);
    (mbid, decode_ab_payload_11b(&payload))
}

fn decode_ab_payload_11b(buf: &[u8; AB_PAYLOAD_BYTES]) -> AcousticBrainzRecord {
    let bpm_raw = u16::from_le_bytes([buf[0], buf[1]]);
    let ks_raw = buf[2];
    let loud_raw = i16::from_le_bytes([buf[3], buf[4]]);
    let dyn_raw = u16::from_le_bytes([buf[5], buf[6]]);
    let dance_raw = u16::from_le_bytes([buf[7], buf[8]]);
    let onset_raw = u16::from_le_bytes([buf[9], buf[10]]);

    let bpm = (bpm_raw != u16::MAX).then(|| round_1(f64::from(bpm_raw) / 10.0));
    let (key, scale) = if ks_raw != 255 {
        let ki = usize::from(ks_raw >> 2);
        let si = ks_raw & 0x03;
        let k = KEY_NAMES.get(ki).map(|&s| s.to_owned());
        let sc = match si {
            0 => Some("major".to_owned()),
            1 => Some("minor".to_owned()),
            _ => None,
        };
        (k, sc)
    } else {
        (None, None)
    };
    let loudness = (loud_raw != i16::MIN).then(|| round_2(f64::from(loud_raw) / 100.0));
    let dyn_cplx = (dyn_raw != u16::MAX).then(|| round_2(f64::from(dyn_raw) / 100.0));
    let danceability = (dance_raw != u16::MAX).then(|| round_2(f64::from(dance_raw) / 100.0));
    let onset_rate = (onset_raw != u16::MAX).then(|| round_2(f64::from(onset_raw) / 100.0));

    AcousticBrainzRecord {
        bpm,
        key,
        scale,
        loudness,
        dyn_cplx,
        danceability,
        onset_rate,
        n_sub: None,
    }
}

fn round_1(v: f64) -> f64 {
    let r = (v * 10.0).round() / 10.0;
    if r == 0.0 { 0.0 } else { r }
}

fn round_2(v: f64) -> f64 {
    let r = (v * 100.0).round() / 100.0;
    if r == 0.0 { 0.0 } else { r }
}

fn median_rounded(mut vals: Vec<f64>, round_fn: fn(f64) -> f64) -> Option<f64> {
    if vals.is_empty() {
        return None;
    }
    vals.sort_by(f64::total_cmp);
    let mid = vals.len() / 2;
    let raw = if vals.len() % 2 == 1 {
        vals[mid]
    } else {
        (vals[mid - 1] + vals[mid]) / 2.0
    };
    Some(round_fn(raw))
}

/// Deterministically merge one or more AcousticBrainz rows sharing the same
/// canonical recording MBID (for example after `recording_gid_redirect`).
///
/// Computes median `bpm` (1 decimal), modal `(key, scale)` (tie-broken by
/// count desc then lexicographic `(key, scale)` asc), median `loudness` /
/// `dyn_cplx` / `danceability` / `onset_rate` (2 decimals), and sets
/// `n_sub = Some(total_submissions)` whenever more than one submission merged.
pub fn aggregate_ab_records(records: &[AcousticBrainzRecord]) -> AcousticBrainzRecord {
    if records.is_empty() {
        return AcousticBrainzRecord {
            bpm: None,
            key: None,
            scale: None,
            loudness: None,
            dyn_cplx: None,
            danceability: None,
            onset_rate: None,
            n_sub: None,
        };
    }
    if records.len() == 1 {
        return records[0].clone();
    }

    let bpms: Vec<f64> = records.iter().filter_map(|r| r.bpm).collect();
    let louds: Vec<f64> = records.iter().filter_map(|r| r.loudness).collect();
    let dyns: Vec<f64> = records.iter().filter_map(|r| r.dyn_cplx).collect();
    let dances: Vec<f64> = records.iter().filter_map(|r| r.danceability).collect();
    let onsets: Vec<f64> = records.iter().filter_map(|r| r.onset_rate).collect();

    let mut ks_counts: BTreeMap<(Option<&str>, Option<&str>), usize> = BTreeMap::new();
    for r in records {
        if r.key.is_some() || r.scale.is_some() {
            *ks_counts
                .entry((r.key.as_deref(), r.scale.as_deref()))
                .or_insert(0) += 1;
        }
    }
    let (key, scale) = ks_counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
        .map(|((k, s), _)| (k.map(ToOwned::to_owned), s.map(ToOwned::to_owned)))
        .unwrap_or((None, None));

    let total_sub: u32 = records
        .iter()
        .map(|r| r.n_sub.unwrap_or(1))
        .fold(0u32, u32::saturating_add);

    AcousticBrainzRecord {
        bpm: median_rounded(bpms, round_1),
        key,
        scale,
        loudness: median_rounded(louds, round_2),
        dyn_cplx: median_rounded(dyns, round_2),
        danceability: median_rounded(dances, round_2),
        onset_rate: median_rounded(onsets, round_2),
        n_sub: (total_sub > 1).then_some(total_sub),
    }
}

/// Compile `layer2/acousticbrainz` (`0x0011`, 4,096 shards) by streaming the
/// pre-packed `offset == 0` `ab_core_rows_27b.bin.zst` archive, optionally
/// resolving `recording_gid_redirect` and deterministically aggregating any
/// canonical-MBID collisions before shard serialization.
#[allow(clippy::too_many_arguments)]
pub fn build_acousticbrainz(
    ab_rows_zst: &Path,
    pg: Option<&PgClient>,
    id_inputs_dir: Option<&Path>,
    out_dir: &Path,
    work_dir: &Path,
    gen_id: &str,
    zstd_level: i32,
    blob_store: &BlobStore,
) -> Result<(NamespaceMeta, NamespaceStats, CorpusCensus), CompilerError> {
    let t0 = Instant::now();
    let redirects = load_recording_redirect_map(pg, id_inputs_dir)?;

    let spec = NamespaceId::Layer2AcousticBrainz.spec();
    let n_shards = spec.default_n_shards;
    let depth = spec.default_depth;
    let n_buckets = super_bucket_count(n_shards);
    let shards_per_bucket = n_shards / (n_buckets as u32);

    let ns_work = work_dir.join("ns_17_layer2_acousticbrainz");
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

    let path_str = ab_rows_zst.display().to_string();
    let file = File::open(ab_rows_zst).map_err(|e| CompilerError::io(&path_str, e))?;
    let mut decoder = zstd::stream::read::Decoder::new(BufReader::with_capacity(1 << 20, file))
        .map_err(|e| CompilerError::io(&path_str, e))?;

    let mut row_buf = [0u8; AB_ROW_BYTES];
    loop {
        match read_exact_or_clean_eof(&mut decoder, &mut row_buf) {
            Ok(false) => break,
            Ok(true) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Err(CompilerError::Archive {
                    path: path_str,
                    message: "truncated 27-byte AcousticBrainz row".into(),
                });
            }
            Err(e) => return Err(CompilerError::io(&path_str, e)),
        }

        let mut raw_mbid = [0u8; 16];
        raw_mbid.copy_from_slice(&row_buf[0..16]);
        let canon_mbid = redirects.get(&raw_mbid).copied().unwrap_or(raw_mbid);
        let key = format!("rec:{}", format_uuid_bytes(&canon_mbid));
        let sid = shard_id(key.as_bytes(), n_shards)?;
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
        w.write_all(&canon_mbid)
            .map_err(|e| CompilerError::io(err_path(), e))?;
        w.write_all(&row_buf[16..27])
            .map_err(|e| CompilerError::io(err_path(), e))?;
    }

    for (b, w) in writers.iter_mut().enumerate() {
        let p = ns_work.join(format!("frag_b{b:03}.bin"));
        w.flush()
            .map_err(|e| CompilerError::io(p.display().to_string(), e))?;
    }
    drop(writers);

    let mut finalizer = StreamingShardFinalizer::new(
        NamespaceId::Layer2AcousticBrainz,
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

        let mut shard_maps: Vec<HashMap<[u8; 16], Vec<[u8; AB_PAYLOAD_BYTES]>>> =
            (0..shards_per_bucket).map(|_| HashMap::new()).collect();

        let mut frag = [0u8; AB_FRAG_BYTES];
        loop {
            if !read_exact_or_clean_eof(&mut reader, &mut frag)
                .map_err(|e| CompilerError::io(&frag_str, e))?
            {
                break;
            }
            let sid = u32::from_le_bytes([frag[0], frag[1], frag[2], frag[3]]);
            let local = sid.saturating_sub(base_sid) as usize;
            if local >= shard_maps.len() {
                continue;
            }
            let mut mbid = [0u8; 16];
            mbid.copy_from_slice(&frag[4..20]);
            let mut payload = [0u8; AB_PAYLOAD_BYTES];
            payload.copy_from_slice(&frag[20..31]);
            shard_maps[local].entry(mbid).or_default().push(payload);
        }
        drop(reader);
        let _ = fs::remove_file(&frag_path);

        let mut bucket_census = CorpusCensus::default();
        let mut shards_out: Vec<Vec<(Vec<u8>, Vec<u8>)>> =
            Vec::with_capacity(shards_per_bucket as usize);

        for map in shard_maps {
            let mut recs = Vec::with_capacity(map.len());
            for (canon_mbid, payloads) in map {
                let decoded: Vec<AcousticBrainzRecord> =
                    payloads.iter().map(decode_ab_payload_11b).collect();
                let rec = aggregate_ab_records(&decoded);
                observe_acousticbrainz_census(&mut bucket_census, &rec);
                let key = format!("rec:{}", format_uuid_bytes(&canon_mbid));
                let body =
                    serde_json::to_vec(&rec).map_err(|e| CompilerError::Json(e.to_string()))?;
                recs.push((key.into_bytes(), body));
            }
            shards_out.push(recs);
        }

        finalizer.merge_census(&bucket_census);
        finalizer.process_bucket(b, shards_out, blob_store)?;
    }

    finalizer.finish(out_dir, gen_id, t0)
}

fn load_recording_redirect_map(
    pg: Option<&PgClient>,
    id_inputs_dir: Option<&Path>,
) -> Result<HashMap<[u8; 16], [u8; 16]>, CompilerError> {
    let (Some(pg_client), Some(dir)) = (pg, id_inputs_dir) else {
        return Ok(HashMap::new());
    };
    if !parquet_has_table(dir, "recording_gid_redirect") {
        return Ok(HashMap::new());
    }
    let files = resolve_parquet_files(dir, "recording_gid_redirect")?;
    let mut old_to_new_id: Vec<([u8; 16], i32)> = Vec::new();
    let mut needed_ids: HashSet<i32> = HashSet::new();
    for_each_parquet_row(&files, &["gid", "new_id"], |row| {
        if let (Some(gid_s), Some(new_id)) = (row_opt_string(row, 0), row_opt_i32(row, 1))
            && let Ok(old_b) = parse_uuid_bytes(&gid_s.trim().to_ascii_lowercase())
        {
            old_to_new_id.push((old_b, new_id));
            needed_ids.insert(new_id);
        }
        Ok(())
    })?;

    if needed_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let mut id_to_canon: HashMap<i32, [u8; 16]> = HashMap::with_capacity(needed_ids.len());
    pg_client.stream_copy(
        "acousticbrainz.mb_recording_gids",
        "SELECT id, gid::text FROM mb.recording",
        |row| {
            let id = row.req_i32(0, "mb.recording")?;
            if needed_ids.contains(&id) {
                let gid_s = row.req_str(1, "mb.recording")?.to_ascii_lowercase();
                if let Ok(canon) = parse_uuid_bytes(&gid_s) {
                    id_to_canon.insert(id, canon);
                }
            }
            Ok(())
        },
    )?;

    let mut out = HashMap::with_capacity(old_to_new_id.len());
    for (old_b, new_id) in old_to_new_id {
        if let Some(&canon) = id_to_canon.get(&new_id)
            && canon != old_b
        {
            out.insert(old_b, canon);
        }
    }
    Ok(out)
}

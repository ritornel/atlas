use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use atlas_format::caps::{
    CorpusCensus, MAX_DICT_RAW_BYTES, MAX_KEY_BYTES_EMIT, MAX_OVERFLOW_PAGE_RAW_BYTES,
    MAX_OVERFLOW_PAGES, MAX_OVERFLOW_RAW_BYTES, OVERFLOW_RECORD_THRESHOLD_BYTES,
};
use atlas_format::codec::{ObjectClass, ZstdDict, compress_blob, compress_shard, train_dict};
use atlas_format::envelope::{
    FLAG_DICT, FLAG_ZSTD, MerkleTree, RMA1_HEADER_LEN, encode_rma1_shard, leaf_hash,
};
use atlas_format::manifest::{BlobMeta, DictMeta, NamespaceMeta};
use atlas_format::registry::{NamespaceId, shard_gen_rel_path, shard_id};
use atlas_format::shard::{
    OverflowStub, RecordKind, ShardRecord, encode_overflow_stub, encode_sorted_records,
};
use rayon::prelude::*;

use crate::census::{NamespaceStats, wire_percentiles};
use crate::error::CompilerError;
use crate::helpers::{read_exact_or_clean_eof, write_atomic};

/// Maximum deterministic sample records collected for zstd dictionary training.
const DICT_MAX_SAMPLES: usize = 8_000;
/// Minimum sample record length considered for zstd dictionary training.
const DICT_MIN_SAMPLE_LEN: usize = 8;
/// Minimum total sample bytes required before attempting zstd dictionary training.
const DICT_MIN_TOTAL_BYTES: usize = 16_384;
/// Minimum sample count required before attempting zstd dictionary training.
const DICT_MIN_SAMPLE_COUNT: usize = 16;

/// Thread-safe writer for content-addressed `/v1/blobs/{blake3}.zst` files and
/// transitive blob ledger (`gen_blobs.txt`).
#[derive(Debug)]
pub struct BlobStore {
    blobs_dir: PathBuf,
    ledger: Mutex<BTreeSet<String>>,
}

impl BlobStore {
    pub fn new(out_dir: &Path) -> Result<Self, CompilerError> {
        let blobs_dir = out_dir.join("v1").join("blobs");
        fs::create_dir_all(&blobs_dir)
            .map_err(|e| CompilerError::io(blobs_dir.display().to_string(), e))?;
        Ok(Self {
            blobs_dir,
            ledger: Mutex::new(BTreeSet::new()),
        })
    }

    /// Compress `raw` according to `class`, write `/v1/blobs/{blake3_wire}.zst`,
    /// record its hash in the transitive ledger, and return `BlobMeta`.
    pub fn write_blob(
        &self,
        raw: &[u8],
        level: i32,
        class: ObjectClass,
    ) -> Result<BlobMeta, CompilerError> {
        let wire = compress_blob(raw, level, class)?;
        let digest = blake3::hash(&wire);
        let hex_hash = hex::encode(digest.as_bytes());
        let path = self.blobs_dir.join(format!("{hex_hash}.zst"));

        // Content-addressed: verify existing blob digest instead of trusting byte length.
        if path.exists() {
            let existing =
                fs::read(&path).map_err(|e| CompilerError::io(path.display().to_string(), e))?;
            let actual_hex = blake3::hash(&existing).to_hex();
            if actual_hex.as_str() != hex_hash {
                return Err(CompilerError::Archive {
                    path: path.display().to_string(),
                    message: format!(
                        "existing content-addressed blob digest mismatch: \
                         expected {hex_hash}, got {actual_hex}"
                    ),
                });
            }
        } else {
            write_atomic(&path, &wire)?;
        }

        {
            let mut guard = self
                .ledger
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.insert(hex_hash.clone());
        }

        Ok(BlobMeta {
            blake3: hex_hash,
            wire_bytes: wire.len(),
            raw_bytes: raw.len(),
        })
    }

    /// Compress and write a trained `ZstdDict` as a content-addressed blob.
    pub fn write_dict(&self, dict: &ZstdDict, level: i32) -> Result<DictMeta, CompilerError> {
        let meta = self.write_blob(dict.bytes(), level, ObjectClass::Dict)?;
        Ok(DictMeta {
            blake3: meta.blake3,
            dict_id: dict.dict_id(),
            wire_bytes: meta.wire_bytes,
            raw_bytes: meta.raw_bytes,
        })
    }

    /// Return all sorted, deduplicated transitive blob hashes written in this run.
    pub fn sorted_hashes(&self) -> Vec<String> {
        let guard = self
            .ledger
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.iter().cloned().collect()
    }
}

/// Choose the number of disk super-buckets for a namespace of `n_shards`.
pub const fn super_bucket_count(n_shards: u32) -> usize {
    if n_shards >= 65_536 {
        64
    } else if n_shards >= 16_384 {
        16
    } else if n_shards >= 2_048 {
        8
    } else {
        1
    }
}

/// Disk-backed super-bucket partitioner for arbitrary `(key, body)` records
/// belonging to one Atlas v1 namespace.
#[derive(Debug)]
pub struct NamespacePartitioner {
    ns: NamespaceId,
    n_shards: u32,
    depth: u8,
    n_buckets: usize,
    shards_per_bucket: u32,
    ns_work_dir: PathBuf,
    writers: Vec<BufWriter<File>>,
}

impl NamespacePartitioner {
    pub fn create(
        ns: NamespaceId,
        work_dir: &Path,
        n_shards_override: Option<u32>,
    ) -> Result<Self, CompilerError> {
        let spec = ns.spec();
        let n_shards = n_shards_override.unwrap_or(spec.default_n_shards);
        if !n_shards.is_power_of_two() || n_shards == 0 {
            return Err(CompilerError::InvalidArgs(format!(
                "n_shards must be a power of two, got {n_shards}"
            )));
        }
        let depth = n_shards.trailing_zeros() as u8;
        let n_buckets = super_bucket_count(n_shards).min(n_shards as usize);
        let shards_per_bucket = n_shards / (n_buckets as u32);
        let ns_slug = spec.path.replace('/', "_");
        let ns_work_dir = work_dir.join(format!("ns_{}_{}", spec.id.as_u16(), ns_slug));
        if ns_work_dir.exists() {
            fs::remove_dir_all(&ns_work_dir)
                .map_err(|e| CompilerError::io(ns_work_dir.display().to_string(), e))?;
        }
        fs::create_dir_all(&ns_work_dir)
            .map_err(|e| CompilerError::io(ns_work_dir.display().to_string(), e))?;

        let mut writers = Vec::with_capacity(n_buckets);
        for b in 0..n_buckets {
            let p = ns_work_dir.join(format!("raw_b{b:03}.bin"));
            let f = File::create(&p).map_err(|e| CompilerError::io(p.display().to_string(), e))?;
            writers.push(BufWriter::with_capacity(256 * 1024, f));
        }

        Ok(Self {
            ns,
            n_shards,
            depth,
            n_buckets,
            shards_per_bucket,
            ns_work_dir,
            writers,
        })
    }

    pub fn n_shards(&self) -> u32 {
        self.n_shards
    }

    /// Append one `(key, body)` record into its deterministic super-bucket file.
    pub fn push(&mut self, key: &[u8], body: &[u8]) -> Result<(), CompilerError> {
        let sid = shard_id(key, self.n_shards)?;
        let bucket = (sid / self.shards_per_bucket) as usize;
        let key_len = u16::try_from(key.len()).map_err(|_| {
            CompilerError::InvalidArgs(format!("key length {} exceeds u16", key.len()))
        })?;
        let body_len = u32::try_from(body.len()).map_err(|_| {
            CompilerError::InvalidArgs(format!("body length {} exceeds u32", body.len()))
        })?;
        let w = &mut self.writers[bucket];
        let p = self.ns_work_dir.join(format!("raw_b{bucket:03}.bin"));
        let err_path = || p.display().to_string();
        w.write_all(&sid.to_le_bytes())
            .map_err(|e| CompilerError::io(err_path(), e))?;
        w.write_all(&key_len.to_le_bytes())
            .map_err(|e| CompilerError::io(err_path(), e))?;
        w.write_all(key)
            .map_err(|e| CompilerError::io(err_path(), e))?;
        w.write_all(&body_len.to_le_bytes())
            .map_err(|e| CompilerError::io(err_path(), e))?;
        w.write_all(body)
            .map_err(|e| CompilerError::io(err_path(), e))?;
        Ok(())
    }

    /// Finalize all `B` super-buckets into verified `RMA1` shard files,
    /// cleaning up temporary work files on completion.
    pub fn finalize(
        mut self,
        out_dir: &Path,
        gen_id: &str,
        zstd_level: i32,
        blob_store: &BlobStore,
        extra_census: CorpusCensus,
    ) -> Result<(NamespaceMeta, NamespaceStats, CorpusCensus), CompilerError> {
        let t0 = Instant::now();
        for (b, w) in self.writers.iter_mut().enumerate() {
            let p = self.ns_work_dir.join(format!("raw_b{b:03}.bin"));
            w.flush()
                .map_err(|e| CompilerError::io(p.display().to_string(), e))?;
        }
        drop(self.writers);

        let spec = self.ns.spec();
        let (dict, dict_meta) = if spec.uses_dict {
            train_dict_from_buckets(
                &self.ns_work_dir,
                self.n_buckets,
                self.shards_per_bucket,
                zstd_level,
                blob_store,
            )?
        } else {
            (None, None)
        };

        let mut finalizer = StreamingShardFinalizer::new(
            self.ns,
            self.n_shards,
            self.depth,
            self.n_buckets,
            self.shards_per_bucket,
            self.ns_work_dir.clone(),
            zstd_level,
            dict,
            dict_meta,
            extra_census,
        );

        for b in 0..self.n_buckets {
            let raw_path = self.ns_work_dir.join(format!("raw_b{b:03}.bin"));
            let shards = load_raw_bucket(&raw_path, b, self.shards_per_bucket)?;
            let _ = fs::remove_file(&raw_path);
            finalizer.process_bucket(b, shards, blob_store)?;
        }

        finalizer.finish(out_dir, gen_id, t0)
    }
}

/// Incremental super-bucket shard finalizer that accepts one assembled bucket
/// (`shards_per_bucket` shards) at a time so `albums` and `people` never spill
/// assembled JSON twice.
#[derive(Debug)]
pub struct StreamingShardFinalizer {
    ns: NamespaceId,
    n_shards: u32,
    depth: u8,
    n_buckets: usize,
    shards_per_bucket: u32,
    ns_work_dir: PathBuf,
    zstd_level: i32,
    dict: Option<ZstdDict>,
    dict_meta: Option<DictMeta>,
    leaf_hashes: Vec<[u8; 32]>,
    wire_sizes: Vec<usize>,
    non_empty_shards: u32,
    record_count: u64,
    total_raw_bytes: u64,
    total_wire_bytes: u64,
    overflow_wire_bytes: u64,
    census: CorpusCensus,
}

impl StreamingShardFinalizer {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        ns: NamespaceId,
        n_shards: u32,
        depth: u8,
        n_buckets: usize,
        shards_per_bucket: u32,
        ns_work_dir: PathBuf,
        zstd_level: i32,
        dict: Option<ZstdDict>,
        dict_meta: Option<DictMeta>,
        initial_census: CorpusCensus,
    ) -> Self {
        Self {
            ns,
            n_shards,
            depth,
            n_buckets,
            shards_per_bucket,
            ns_work_dir,
            zstd_level,
            dict,
            dict_meta,
            leaf_hashes: vec![[0u8; 32]; n_shards as usize],
            wire_sizes: vec![0usize; n_shards as usize],
            non_empty_shards: 0,
            record_count: 0,
            total_raw_bytes: 0,
            total_wire_bytes: 0,
            overflow_wire_bytes: 0,
            census: initial_census,
        }
    }

    pub fn set_dict(&mut self, dict: Option<ZstdDict>, dict_meta: Option<DictMeta>) {
        self.dict = dict;
        self.dict_meta = dict_meta;
    }

    pub fn merge_census(&mut self, other: &CorpusCensus) {
        self.census.merge(other);
    }

    /// Compress all shards in bucket `b` in parallel, compute Merkle leaves,
    /// write overflow blobs, and stage compressed bytes into `comp_b{b:03}.tmp`.
    pub fn process_bucket(
        &mut self,
        bucket_idx: usize,
        mut shards: Vec<Vec<(Vec<u8>, Vec<u8>)>>,
        blob_store: &BlobStore,
    ) -> Result<(), CompilerError> {
        let base_sid = (bucket_idx as u32) * self.shards_per_bucket;
        let ns_id = self.ns.as_u16();
        let n_shards = self.n_shards;
        let depth = self.depth;
        let zstd_level = self.zstd_level;
        let is_binary_dur = self.ns.spec().is_binary_dur;
        let dict_ref = self.dict.as_ref();
        let flags = FLAG_ZSTD | if dict_ref.is_some() { FLAG_DICT } else { 0 };
        let dict_id = dict_ref.map_or(0, ZstdDict::dict_id);

        let results: Vec<Result<ShardBuildResult, CompilerError>> = shards
            .par_iter_mut()
            .enumerate()
            .map(|(local_idx, recs)| {
                let sid = base_sid + local_idx as u32;
                build_single_shard(
                    ns_id,
                    sid,
                    n_shards,
                    depth,
                    flags,
                    dict_id,
                    zstd_level,
                    is_binary_dur,
                    dict_ref,
                    recs,
                    blob_store,
                )
            })
            .collect();

        let comp_path = self.ns_work_dir.join(format!("comp_b{bucket_idx:03}.tmp"));
        let comp_str = comp_path.display().to_string();
        let comp_file = File::create(&comp_path).map_err(|e| CompilerError::io(&comp_str, e))?;
        let mut comp_writer = BufWriter::with_capacity(1 << 20, comp_file);

        for res in results {
            let r = res?;
            let sid_usize = r.sid as usize;
            self.leaf_hashes[sid_usize] = r.leaf_hash;
            self.wire_sizes[sid_usize] = r.total_wire_bytes;
            if r.record_count > 0 {
                self.non_empty_shards += 1;
            }
            self.record_count += r.record_count as u64;
            self.total_raw_bytes += r.uncompressed_len as u64;
            self.total_wire_bytes += r.total_wire_bytes as u64;
            self.overflow_wire_bytes += r.overflow_wire_bytes;
            self.census.merge(&r.census);

            comp_writer
                .write_all(&r.sid.to_le_bytes())
                .map_err(|e| CompilerError::io(&comp_str, e))?;
            comp_writer
                .write_all(&r.uncompressed_len.to_le_bytes())
                .map_err(|e| CompilerError::io(&comp_str, e))?;
            let comp_len = u32::try_from(r.compressed.len())
                .map_err(|_| CompilerError::InvalidArgs("compressed shard exceeds u32".into()))?;
            comp_writer
                .write_all(&comp_len.to_le_bytes())
                .map_err(|e| CompilerError::io(&comp_str, e))?;
            comp_writer
                .write_all(&r.compressed)
                .map_err(|e| CompilerError::io(&comp_str, e))?;
        }
        comp_writer
            .flush()
            .map_err(|e| CompilerError::io(&comp_str, e))?;
        Ok(())
    }

    /// Build the namespace Merkle tree, stream all staged compressed buckets in
    /// parallel to emit final `v1/{gen}/{ns_path}/{sid:05x}.bin` files, and
    /// remove scratch files.
    pub fn finish(
        self,
        out_dir: &Path,
        gen_id: &str,
        started_at: Instant,
    ) -> Result<(NamespaceMeta, NamespaceStats, CorpusCensus), CompilerError> {
        let tree = MerkleTree::build(&self.leaf_hashes)?;
        let root_hex = hex::encode(tree.root());
        let ns_out_dir = out_dir.join("v1").join(gen_id).join(self.ns.path());
        fs::create_dir_all(&ns_out_dir)
            .map_err(|e| CompilerError::io(ns_out_dir.display().to_string(), e))?;

        let flags = FLAG_ZSTD | if self.dict.is_some() { FLAG_DICT } else { 0 };
        let dict_id = self.dict.as_ref().map_or(0, ZstdDict::dict_id);
        let gen_root = out_dir.join("v1").join(gen_id);
        let ns = self.ns;

        (0..self.n_buckets).into_par_iter().try_for_each(|b| {
            let comp_path = self.ns_work_dir.join(format!("comp_b{b:03}.tmp"));
            let comp_str = comp_path.display().to_string();
            let file = File::open(&comp_path).map_err(|e| CompilerError::io(&comp_str, e))?;
            let mut reader = BufReader::with_capacity(1 << 20, file);
            let mut hdr = [0u8; 12];
            let mut comp_buf = Vec::new();

            loop {
                if !read_exact_or_clean_eof(&mut reader, &mut hdr)
                    .map_err(|e| CompilerError::io(&comp_str, e))?
                {
                    break;
                }
                let sid = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
                let uncomp_len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
                let comp_len = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;
                comp_buf.resize(comp_len, 0);
                reader
                    .read_exact(&mut comp_buf)
                    .map_err(|e| CompilerError::io(&comp_str, e))?;

                let proof = tree.proof(sid)?;
                let wire = encode_rma1_shard(flags, dict_id, uncomp_len, &proof, &comp_buf)?;
                let rel = shard_gen_rel_path(ns, sid)?;
                let target = gen_root.join(rel);
                fs::write(&target, &wire)
                    .map_err(|e| CompilerError::io(target.display().to_string(), e))?;
            }
            drop(reader);
            let _ = fs::remove_file(&comp_path);
            Ok::<(), CompilerError>(())
        })?;

        let _ = fs::remove_dir_all(&self.ns_work_dir);

        let (p50, p95, p99, max_wire) = wire_percentiles(&self.wire_sizes);
        let meta = NamespaceMeta {
            n_shards: self.n_shards,
            depth: self.depth,
            merkle_root: root_hex,
            dict: self.dict_meta.clone(),
            optional: self.ns.spec().optional_by_default,
        };
        let stats = NamespaceStats {
            ns_id: self.ns.as_u16(),
            ns_path: self.ns.path().to_owned(),
            n_shards: self.n_shards,
            non_empty_shards: self.non_empty_shards,
            record_count: self.record_count,
            total_raw_bytes: self.total_raw_bytes,
            total_wire_bytes: self.total_wire_bytes,
            overflow_single: self.census.overflow_records_single,
            overflow_chunked: self.census.overflow_records_chunked,
            overflow_wire_bytes: self.overflow_wire_bytes,
            p50_wire_bytes: p50,
            p95_wire_bytes: p95,
            p99_wire_bytes: p99,
            max_wire_bytes: max_wire,
            max_raw_bytes: self.census.max_shard_raw_bytes,
            dict: self.dict_meta,
            elapsed_secs: started_at.elapsed().as_secs_f64(),
        };
        Ok((meta, stats, self.census))
    }
}

/// Deterministically train a `64 KiB` zstd dictionary from up to `8,000`
/// sorted sample records (`8 <= len <= 48_000`) and write it to `blob_store`.
pub fn train_namespace_dict(
    samples: &[Vec<u8>],
    zstd_level: i32,
    blob_store: &BlobStore,
) -> Result<(Option<ZstdDict>, Option<DictMeta>), CompilerError> {
    let total_bytes: usize = samples.iter().map(Vec::len).sum();
    if samples.len() < DICT_MIN_SAMPLE_COUNT || total_bytes < DICT_MIN_TOTAL_BYTES {
        return Ok((None, None));
    }
    match train_dict(samples, MAX_DICT_RAW_BYTES) {
        Ok(dict) => {
            let meta = blob_store.write_dict(&dict, zstd_level)?;
            Ok((Some(dict), Some(meta)))
        }
        Err(_) => Ok((None, None)),
    }
}

fn train_dict_from_buckets(
    ns_work_dir: &Path,
    n_buckets: usize,
    shards_per_bucket: u32,
    zstd_level: i32,
    blob_store: &BlobStore,
) -> Result<(Option<ZstdDict>, Option<DictMeta>), CompilerError> {
    let mut samples: Vec<Vec<u8>> = Vec::with_capacity(DICT_MAX_SAMPLES);
    for b in 0..n_buckets {
        if samples.len() >= DICT_MAX_SAMPLES {
            break;
        }
        let raw_path = ns_work_dir.join(format!("raw_b{b:03}.bin"));
        let mut shards = load_raw_bucket(&raw_path, b, shards_per_bucket)?;
        for recs in &mut shards {
            if samples.len() >= DICT_MAX_SAMPLES {
                break;
            }
            recs.sort_by(|a, b| a.0.cmp(&b.0));
            for (_, body) in recs.iter() {
                if samples.len() >= DICT_MAX_SAMPLES {
                    break;
                }
                if (DICT_MIN_SAMPLE_LEN..=OVERFLOW_RECORD_THRESHOLD_BYTES).contains(&body.len()) {
                    samples.push(body.clone());
                }
            }
        }
    }
    train_namespace_dict(&samples, zstd_level, blob_store)
}

/// Collect deterministic dictionary training samples from an already-assembled
/// bucket 0 (sorted strictly by `(sid, key)`).
pub fn collect_samples_from_shards(shards: &[Vec<(Vec<u8>, Vec<u8>)>]) -> Vec<Vec<u8>> {
    let mut samples = Vec::with_capacity(DICT_MAX_SAMPLES);
    for recs in shards {
        if samples.len() >= DICT_MAX_SAMPLES {
            break;
        }
        let mut idx_order: Vec<usize> = (0..recs.len()).collect();
        idx_order.sort_by(|&a, &b| recs[a].0.cmp(&recs[b].0));
        for idx in idx_order {
            if samples.len() >= DICT_MAX_SAMPLES {
                break;
            }
            let body = &recs[idx].1;
            if (DICT_MIN_SAMPLE_LEN..=OVERFLOW_RECORD_THRESHOLD_BYTES).contains(&body.len()) {
                samples.push(body.clone());
            }
        }
    }
    samples
}

/// One shard's unsorted list of `(key_bytes, body_bytes)` pairs.
pub type ShardBucketRecords = Vec<(Vec<u8>, Vec<u8>)>;

fn load_raw_bucket(
    raw_path: &Path,
    bucket_idx: usize,
    shards_per_bucket: u32,
) -> Result<Vec<ShardBucketRecords>, CompilerError> {
    let mut shards = vec![Vec::new(); shards_per_bucket as usize];
    let path_str = raw_path.display().to_string();
    let file = File::open(raw_path).map_err(|e| CompilerError::io(&path_str, e))?;
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let base_sid = (bucket_idx as u32) * shards_per_bucket;
    let mut sid_klen = [0u8; 6];
    let mut blen_buf = [0u8; 4];

    loop {
        if !read_exact_or_clean_eof(&mut reader, &mut sid_klen)
            .map_err(|e| CompilerError::io(&path_str, e))?
        {
            break;
        }
        let sid = u32::from_le_bytes([sid_klen[0], sid_klen[1], sid_klen[2], sid_klen[3]]);
        let klen = u16::from_le_bytes([sid_klen[4], sid_klen[5]]) as usize;
        let mut key = vec![0u8; klen];
        reader
            .read_exact(&mut key)
            .map_err(|e| CompilerError::io(&path_str, e))?;
        reader
            .read_exact(&mut blen_buf)
            .map_err(|e| CompilerError::io(&path_str, e))?;
        let blen = u32::from_le_bytes(blen_buf) as usize;
        let mut body = vec![0u8; blen];
        reader
            .read_exact(&mut body)
            .map_err(|e| CompilerError::io(&path_str, e))?;

        let local = sid.saturating_sub(base_sid) as usize;
        if local < shards.len() {
            shards[local].push((key, body));
        }
    }
    Ok(shards)
}

struct ShardBuildResult {
    sid: u32,
    leaf_hash: [u8; 32],
    uncompressed_len: u32,
    compressed: Vec<u8>,
    total_wire_bytes: usize,
    record_count: usize,
    overflow_wire_bytes: u64,
    census: CorpusCensus,
}

#[allow(clippy::too_many_arguments)]
fn build_single_shard(
    ns_id: u16,
    sid: u32,
    n_shards: u32,
    depth: u8,
    flags: u8,
    dict_id: u32,
    zstd_level: i32,
    is_binary_dur: bool,
    dict: Option<&ZstdDict>,
    recs: &mut Vec<(Vec<u8>, Vec<u8>)>,
    blob_store: &BlobStore,
) -> Result<ShardBuildResult, CompilerError> {
    let mut census = CorpusCensus::default();
    let mut overflow_wire_bytes = 0u64;

    // Sort deterministically by (key, body) and deduplicate identical keys.
    recs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    recs.dedup_by(|a, b| a.0 == b.0);

    let mut prepared: Vec<(Vec<u8>, RecordKind, Vec<u8>)> = Vec::with_capacity(recs.len());
    for (key, body) in recs.drain(..) {
        if key.is_empty() || key.len() > MAX_KEY_BYTES_EMIT {
            census.dropped_overlong_keys = census.dropped_overlong_keys.saturating_add(1);
            continue;
        }
        census.max_key_bytes_untruncated = census.max_key_bytes_untruncated.max(key.len());

        if !is_binary_dur && body.len() > OVERFLOW_RECORD_THRESHOLD_BYTES {
            let (stub_bytes, ov_wire, ov_pages) =
                write_overflow_record(&body, zstd_level, blob_store)?;
            overflow_wire_bytes = overflow_wire_bytes.saturating_add(ov_wire);
            census.max_overflow_raw_bytes = census.max_overflow_raw_bytes.max(body.len());
            census.max_overflow_pages = census.max_overflow_pages.max(ov_pages);
            if ov_pages == 1 {
                census.overflow_records_single = census.overflow_records_single.saturating_add(1);
            } else {
                census.overflow_records_chunked = census.overflow_records_chunked.saturating_add(1);
            }
            prepared.push((key, RecordKind::Overflow, stub_bytes));
        } else {
            prepared.push((key, RecordKind::Inline, body));
        }
    }

    let record_count = prepared.len();
    let shard_recs: Vec<ShardRecord<'_>> = prepared
        .iter()
        .map(|(k, kind, b)| ShardRecord {
            key: k.as_slice(),
            kind: *kind,
            body: b.as_slice(),
        })
        .collect();

    let raw_payload = encode_sorted_records(shard_recs, Some((sid, n_shards)))?;
    let uncompressed_len = u32::try_from(raw_payload.len())
        .map_err(|_| CompilerError::InvalidArgs("shard payload exceeds u32".into()))?;
    let compressed = compress_shard(&raw_payload, zstd_level, dict)?;
    let total_wire_bytes = RMA1_HEADER_LEN + usize::from(depth) * 32 + compressed.len();
    let leaf = leaf_hash(ns_id, sid, flags, dict_id, uncompressed_len, &compressed);

    census.max_records_per_shard = record_count;
    census.max_shard_raw_bytes = raw_payload.len();
    census.max_shard_wire_bytes = total_wire_bytes;

    Ok(ShardBuildResult {
        sid,
        leaf_hash: leaf,
        uncompressed_len,
        compressed,
        total_wire_bytes,
        record_count,
        overflow_wire_bytes,
        census,
    })
}

fn write_overflow_record(
    raw: &[u8],
    zstd_level: i32,
    blob_store: &BlobStore,
) -> Result<(Vec<u8>, u64, usize), CompilerError> {
    if raw.len() > MAX_OVERFLOW_RAW_BYTES {
        return Err(CompilerError::InvalidArgs(format!(
            "overflow record size {} exceeds 16 MiB cap {MAX_OVERFLOW_RAW_BYTES}",
            raw.len()
        )));
    }
    if raw.len() <= MAX_OVERFLOW_PAGE_RAW_BYTES {
        let meta = blob_store.write_blob(raw, zstd_level, ObjectClass::OverflowSingle)?;
        let hash = atlas_format::manifest::validate_blake3_hex(&meta.blake3)?;
        let stub = OverflowStub::Single {
            blake3: hash,
            blake3_hex: meta.blake3,
            raw_bytes: raw.len(),
        };
        let stub_bytes = encode_overflow_stub(&stub)?;
        Ok((stub_bytes, meta.wire_bytes as u64, 1))
    } else {
        let chunks: Vec<&[u8]> = raw.chunks(MAX_OVERFLOW_PAGE_RAW_BYTES).collect();
        if chunks.len() > MAX_OVERFLOW_PAGES {
            return Err(CompilerError::InvalidArgs(format!(
                "overflow page count {} exceeds {MAX_OVERFLOW_PAGES}",
                chunks.len()
            )));
        }
        let mut pages = Vec::with_capacity(chunks.len());
        let mut wire_total = 0u64;
        for chunk in chunks {
            let meta = blob_store.write_blob(chunk, zstd_level, ObjectClass::OverflowPage)?;
            let hash = atlas_format::manifest::validate_blake3_hex(&meta.blake3)?;
            wire_total = wire_total.saturating_add(meta.wire_bytes as u64);
            pages.push((hash, meta.blake3));
        }
        let n_pages = pages.len();
        let stub = OverflowStub::Chunked {
            pages,
            raw_bytes: raw.len(),
        };
        let stub_bytes = encode_overflow_stub(&stub)?;
        Ok((stub_bytes, wire_total, n_pages))
    }
}

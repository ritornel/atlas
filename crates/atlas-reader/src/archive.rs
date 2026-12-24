use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, RwLock};

use atlas_format::caps::{
    MAX_DICT_WIRE_BYTES, MAX_MANIFEST_BYTES, MAX_META_BLOB_WIRE_BYTES,
    MAX_OVERFLOW_PAGE_WIRE_BYTES, MAX_OVERFLOW_SINGLE_WIRE_BYTES, MAX_SHARD_WIRE_BYTES,
};
use atlas_format::codec::{ObjectClass, ZstdDict, decode_shard_payload, decode_verified_blob};
use atlas_format::dur_ds::{DurCellKey, decode_dur_cell};
use atlas_format::envelope::verify_rma1_shard;
use atlas_format::manifest::{Manifest, validate_blake3_hex, validate_generation_id};
use atlas_format::records::validate_namespace_record;
use atlas_format::registry::{NamespaceId, blob_sub_path, shard_gen_rel_path, shard_id};
use atlas_format::shard::{
    OverflowStub, RecordKind, lookup_record, parse_overflow_stub, parse_shard_records,
    reassemble_overflow,
};
use serde::de::DeserializeOwned;

use crate::ReaderError;
use crate::fs_safe::{SafeRoot, parse_local_archive_uri};

/// Cumulative I/O and verification statistics for an `OfflineArchive` handle.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ArchiveStats {
    pub shards_read: u64,
    pub distinct_shards_touched: usize,
    pub shard_wire_bytes: u64,
    pub shard_decompressed_bytes: u64,
    pub blobs_read: u64,
    pub blob_wire_bytes: u64,
    pub blob_decompressed_bytes: u64,
}

/// Result of verifying a single shard in full.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShardVerifyStats {
    pub ns: NamespaceId,
    pub shard_id: u32,
    pub wire_bytes: usize,
    pub decompressed_bytes: usize,
    pub record_count: usize,
    pub overflow_count: usize,
}

#[derive(Debug, Default)]
struct StatsInner {
    shards_read: u64,
    distinct_shards: HashSet<(NamespaceId, u32)>,
    shard_wire_bytes: u64,
    shard_decompressed_bytes: u64,
    blobs_read: u64,
    blob_wire_bytes: u64,
    blob_decompressed_bytes: u64,
}

#[derive(Debug, Clone)]
enum ArchiveLayout {
    /// `<root>/v1/{gen}/manifest.json`, `<root>/v1/{gen}/{ns_path}/{sid:05x}.bin`,
    /// `<root>/v1/blobs/{blake3}.zst`
    VersionedV1 { gen_id: String },
    /// `<root>/manifest.json`, `<root>/{ns_path}/{sid:05x}.bin`,
    /// `<root>/blobs/{blake3}.zst`
    Direct,
}

/// Hardened local `file://` Atlas v1 archive reader.
#[derive(Debug)]
pub struct OfflineArchive {
    root: SafeRoot,
    layout: ArchiveLayout,
    manifest: Manifest,
    manifest_blake3: [u8; 32],
    dict_cache: RwLock<HashMap<[u8; 32], Arc<ZstdDict>>>,
    vocab_cache: RwLock<HashMap<[u8; 32], Arc<Vec<u8>>>>,
    stats: RwLock<StatsInner>,
}

impl OfflineArchive {
    /// Open a local `file://` or filesystem Atlas archive directory.
    ///
    /// Supports both direct snapshot directories (`<dir>/manifest.json`) and
    /// mirror-layout directories (`<dir>/v1/{gen}/manifest.json`).
    pub fn open(
        root_uri: &str,
        explicit_gen: Option<&str>,
        pinned_manifest_blake3: Option<[u8; 32]>,
    ) -> Result<Self, ReaderError> {
        let root_path = parse_local_archive_uri(root_uri)?;
        let root = SafeRoot::open(root_path)?;

        let (layout, manifest_rel) = match explicit_gen {
            Some(gen_id) => {
                validate_generation_id(gen_id)?;
                let rel = format!("v1/{gen_id}/manifest.json");
                (
                    ArchiveLayout::VersionedV1 {
                        gen_id: gen_id.to_string(),
                    },
                    rel,
                )
            }
            None => detect_layout(&root)?,
        };

        let manifest_bytes = root.read_regular_file_bounded(&manifest_rel, MAX_MANIFEST_BYTES)?;
        let manifest_blake3 = *blake3::hash(&manifest_bytes).as_bytes();
        if let Some(expected) = pinned_manifest_blake3
            && manifest_blake3 != expected
        {
            return Err(ReaderError::ManifestPinMismatch {
                expected: hex::encode(expected),
                actual: hex::encode(manifest_blake3),
            });
        }

        let manifest = Manifest::from_json_bytes(&manifest_bytes)?;
        if let ArchiveLayout::VersionedV1 { ref gen_id } = layout
            && &manifest.generation_id != gen_id
        {
            return Err(ReaderError::Format(
                atlas_format::AtlasFormatError::InvalidManifest(format!(
                    "manifest generation_id '{}' != directory '{}'",
                    manifest.generation_id, gen_id
                )),
            ));
        }

        Ok(Self {
            root,
            layout,
            manifest,
            manifest_blake3,
            dict_cache: RwLock::new(HashMap::new()),
            vocab_cache: RwLock::new(HashMap::new()),
            stats: RwLock::new(StatsInner::default()),
        })
    }

    pub fn root(&self) -> &Path {
        self.root.path()
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub fn manifest_blake3(&self) -> [u8; 32] {
        self.manifest_blake3
    }

    pub fn generation_id(&self) -> &str {
        &self.manifest.generation_id
    }

    pub fn has_namespace(&self, ns: NamespaceId) -> bool {
        self.manifest.namespace(ns).is_some()
    }

    pub fn stats(&self) -> ArchiveStats {
        let inner = self
            .stats
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        ArchiveStats {
            shards_read: inner.shards_read,
            distinct_shards_touched: inner.distinct_shards.len(),
            shard_wire_bytes: inner.shard_wire_bytes,
            shard_decompressed_bytes: inner.shard_decompressed_bytes,
            blobs_read: inner.blobs_read,
            blob_wire_bytes: inner.blob_wire_bytes,
            blob_decompressed_bytes: inner.blob_decompressed_bytes,
        }
    }

    pub fn reset_stats(&self) {
        let mut inner = self
            .stats
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *inner = StatsInner::default();
    }

    fn shard_rel_path(&self, ns: NamespaceId, sid: u32) -> Result<String, ReaderError> {
        let sub = shard_gen_rel_path(ns, sid)?;
        Ok(match &self.layout {
            ArchiveLayout::VersionedV1 { gen_id } => format!("v1/{gen_id}/{sub}"),
            ArchiveLayout::Direct => sub,
        })
    }

    fn blob_rel_path(&self, blake3_hex: &str) -> Result<String, ReaderError> {
        let sub = blob_sub_path(blake3_hex)?;
        Ok(match &self.layout {
            ArchiveLayout::VersionedV1 { .. } => format!("v1/{sub}"),
            ArchiveLayout::Direct => sub,
        })
    }

    /// Load and verify a namespace's zstd dictionary (cached by BLAKE3 digest).
    fn load_dict_for_namespace(
        &self,
        ns: NamespaceId,
    ) -> Result<Option<Arc<ZstdDict>>, ReaderError> {
        let meta = self
            .manifest
            .namespace(ns)
            .ok_or_else(|| ReaderError::NamespaceAbsent(ns.path().to_string()))?;
        let Some(dict_meta) = &meta.dict else {
            return Ok(None);
        };
        let hash = validate_blake3_hex(&dict_meta.blake3)?;
        {
            let cache = self
                .dict_cache
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(found) = cache.get(&hash) {
                return Ok(Some(Arc::clone(found)));
            }
        }

        let rel = self.blob_rel_path(&dict_meta.blake3)?;
        let wire = self
            .root
            .read_regular_file_bounded(&rel, MAX_DICT_WIRE_BYTES)?;
        if wire.len() != dict_meta.wire_bytes {
            return Err(ReaderError::Format(
                atlas_format::AtlasFormatError::InvalidNamespaceMeta(format!(
                    "dict wire_bytes {} != manifest {}",
                    wire.len(),
                    dict_meta.wire_bytes
                )),
            ));
        }
        let raw = decode_verified_blob(&wire, &hash, Some(dict_meta.raw_bytes), ObjectClass::Dict)?;
        let dict = Arc::new(ZstdDict::from_verified_bytes(raw, dict_meta.dict_id)?);

        {
            let mut stats = self
                .stats
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            stats.blobs_read += 1;
            stats.blob_wire_bytes += wire.len() as u64;
            stats.blob_decompressed_bytes += dict.bytes().len() as u64;
        }
        {
            let mut cache = self
                .dict_cache
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            cache.insert(hash, Arc::clone(&dict));
        }
        Ok(Some(dict))
    }

    /// Load, Merkle-verify, and bounded-decompress an entire shard payload.
    pub fn load_verified_shard(
        &self,
        ns: NamespaceId,
        sid: u32,
    ) -> Result<(Vec<u8>, usize), ReaderError> {
        let meta = self
            .manifest
            .namespace(ns)
            .ok_or_else(|| ReaderError::NamespaceAbsent(ns.path().to_string()))?;
        let expected_root = validate_blake3_hex(&meta.merkle_root)?;
        let expected_dict_id = meta.dict.as_ref().map(|d| d.dict_id);

        let rel = self.shard_rel_path(ns, sid)?;
        let wire = self
            .root
            .read_regular_file_bounded(&rel, MAX_SHARD_WIRE_BYTES)?;
        let wire_len = wire.len();

        let verified = verify_rma1_shard(
            &wire,
            ns.as_u16(),
            sid,
            meta.depth,
            &expected_root,
            expected_dict_id,
        )?;

        let dict = if verified.header.uses_dict() {
            self.load_dict_for_namespace(ns)?
        } else {
            None
        };

        let raw = decode_shard_payload(
            verified.payload,
            verified.header.flags,
            verified.header.uncompressed_len as usize,
            dict.as_deref(),
        )?;

        {
            let mut stats = self
                .stats
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            stats.shards_read += 1;
            stats.distinct_shards.insert((ns, sid));
            stats.shard_wire_bytes += wire_len as u64;
            stats.shard_decompressed_bytes += raw.len() as u64;
        }

        Ok((raw, wire_len))
    }

    pub(crate) fn resolve_overflow(&self, stub: &OverflowStub) -> Result<Vec<u8>, ReaderError> {
        let max_wire = match stub {
            OverflowStub::Single { .. } => MAX_OVERFLOW_SINGLE_WIRE_BYTES,
            OverflowStub::Chunked { .. } => MAX_OVERFLOW_PAGE_WIRE_BYTES,
        };
        let reassembled = reassemble_overflow(stub, |blob_hex| {
            let rel = self.blob_rel_path(blob_hex)?;
            let wire = self.root.read_regular_file_bounded(&rel, max_wire)?;
            let mut stats = self
                .stats
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            stats.blobs_read += 1;
            stats.blob_wire_bytes += wire.len() as u64;
            Ok::<Vec<u8>, ReaderError>(wire)
        })?;
        {
            let mut stats = self
                .stats
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            stats.blob_decompressed_bytes += reassembled.len() as u64;
        }
        Ok(reassembled)
    }

    /// Fetch and verify a single record by `(ns, key)`, transparently resolving
    /// single or chunked overflow blobs and validating JSON namespace schemas.
    /// Returns `Ok(None)` on a verified miss.
    pub fn get_raw(&self, ns: NamespaceId, key: &[u8]) -> Result<Option<Vec<u8>>, ReaderError> {
        let meta = self
            .manifest
            .namespace(ns)
            .ok_or_else(|| ReaderError::NamespaceAbsent(ns.path().to_string()))?;
        let sid = shard_id(key, meta.n_shards)?;
        let (payload, _) = self.load_verified_shard(ns, sid)?;
        let Some(rec) = lookup_record(&payload, key, sid, meta.n_shards)? else {
            return Ok(None);
        };

        let bytes = match rec.kind {
            RecordKind::Inline => rec.body.to_vec(),
            RecordKind::Overflow => {
                if ns == NamespaceId::IdDurDs {
                    return Err(ReaderError::Format(
                        atlas_format::AtlasFormatError::InvalidDurCell(
                            "id/dur_ds records must be inline, not overflow stubs".into(),
                        ),
                    ));
                }
                let stub = parse_overflow_stub(rec.body)?;
                self.resolve_overflow(&stub)?
            }
        };

        if ns != NamespaceId::IdDurDs {
            validate_namespace_record(ns, &bytes)?;
        }
        Ok(Some(bytes))
    }

    /// Fetch, verify, schema-validate, and deserialize a JSON record from a JSON namespace.
    pub fn get_json<T: DeserializeOwned>(
        &self,
        ns: NamespaceId,
        key: &[u8],
    ) -> Result<Option<T>, ReaderError> {
        if ns == NamespaceId::IdDurDs {
            return Err(ReaderError::Format(
                atlas_format::AtlasFormatError::InvalidJson(
                    "id/dur_ds is a binary namespace, not JSON".into(),
                ),
            ));
        }
        let Some(bytes) = self.get_raw(ns, key)? else {
            return Ok(None);
        };
        let value = serde_json::from_slice(&bytes).map_err(|e| {
            ReaderError::Format(atlas_format::AtlasFormatError::InvalidJson(e.to_string()))
        })?;
        Ok(Some(value))
    }

    /// Fetch and verify a content-addressed meta blob (e.g. `vocab_mb_attrs`,
    /// `vocab_mw_genres`) declared in `manifest.blobs`, cached by BLAKE3 digest.
    pub fn get_vocab_bytes(&self, label: &str) -> Result<Option<Arc<Vec<u8>>>, ReaderError> {
        let Some(blob_meta) = self.manifest.blobs.get(label) else {
            return Ok(None);
        };
        let hash = validate_blake3_hex(&blob_meta.blake3)?;
        {
            let cache = self
                .vocab_cache
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(found) = cache.get(&hash) {
                return Ok(Some(Arc::clone(found)));
            }
        }

        let rel = self.blob_rel_path(&blob_meta.blake3)?;
        let wire = self
            .root
            .read_regular_file_bounded(&rel, MAX_META_BLOB_WIRE_BYTES)?;
        if wire.len() != blob_meta.wire_bytes {
            return Err(ReaderError::Format(
                atlas_format::AtlasFormatError::InvalidManifest(format!(
                    "blob '{label}' wire_bytes {} != manifest {}",
                    wire.len(),
                    blob_meta.wire_bytes
                )),
            ));
        }
        let raw = Arc::new(decode_verified_blob(
            &wire,
            &hash,
            Some(blob_meta.raw_bytes),
            ObjectClass::MetaBlob,
        )?);
        {
            let mut stats = self
                .stats
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            stats.blobs_read += 1;
            stats.blob_wire_bytes += wire.len() as u64;
            stats.blob_decompressed_bytes += raw.len() as u64;
        }
        {
            let mut cache = self
                .vocab_cache
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            cache.insert(hash, Arc::clone(&raw));
        }
        Ok(Some(raw))
    }

    /// Verify all manifest dictionaries and meta blobs.
    pub fn verify_manifest_blobs(&self) -> Result<(usize, usize), ReaderError> {
        let mut dict_count = 0usize;
        for (ns, meta) in self.manifest.known_namespaces() {
            if meta.dict.is_some() {
                self.load_dict_for_namespace(ns)?;
                dict_count += 1;
            }
        }
        let mut blob_count = 0usize;
        for label in self.manifest.blobs.keys() {
            self.get_vocab_bytes(label)?;
            blob_count += 1;
        }
        Ok((dict_count, blob_count))
    }

    /// Fully verify one shard: `RMA1` header, Merkle proof, bounded `zstd`,
    /// complete sorted record framing, shard assignment, overflow blob/page
    /// authentication & reassembly, and namespace schema / binary cell validation.
    pub fn verify_shard(&self, ns: NamespaceId, sid: u32) -> Result<ShardVerifyStats, ReaderError> {
        let meta = self
            .manifest
            .namespace(ns)
            .ok_or_else(|| ReaderError::NamespaceAbsent(ns.path().to_string()))?;
        let (payload, wire_bytes) = self.load_verified_shard(ns, sid)?;
        let records = parse_shard_records(&payload, Some((sid, meta.n_shards)))?;
        let mut overflow_count = 0usize;
        if ns == NamespaceId::IdDurDs {
            for rec in &records {
                if rec.kind != RecordKind::Inline {
                    return Err(ReaderError::Format(
                        atlas_format::AtlasFormatError::InvalidDurCell(
                            "id/dur_ds record must be inline".into(),
                        ),
                    ));
                }
                let cell_key = DurCellKey::from_bytes(rec.key)?;
                let _cell = decode_dur_cell(&cell_key, rec.body)?;
            }
        } else {
            for rec in &records {
                match rec.kind {
                    RecordKind::Inline => {
                        validate_namespace_record(ns, rec.body)?;
                    }
                    RecordKind::Overflow => {
                        let stub = parse_overflow_stub(rec.body)?;
                        let assembled = self.resolve_overflow(&stub)?;
                        validate_namespace_record(ns, &assembled)?;
                        overflow_count += 1;
                    }
                }
            }
        }
        Ok(ShardVerifyStats {
            ns,
            shard_id: sid,
            wire_bytes,
            decompressed_bytes: payload.len(),
            record_count: records.len(),
            overflow_count,
        })
    }
}

fn detect_layout(root: &SafeRoot) -> Result<(ArchiveLayout, String), ReaderError> {
    if root.regular_file_exists_safe("manifest.json")? {
        return Ok((ArchiveLayout::Direct, "manifest.json".into()));
    }

    let entries = root.list_dir_entries_safe("v1").map_err(|err| match err {
        ReaderError::MissingFile(_) => ReaderError::MissingFile(format!(
            "neither '{}/manifest.json' nor '{}/v1/<gen>/manifest.json' found",
            root.path().display(),
            root.path().display()
        )),
        other => other,
    })?;

    let mut gens = Vec::new();
    for name in entries {
        if validate_generation_id(&name).is_ok() {
            let rel = format!("v1/{name}/manifest.json");
            if root.regular_file_exists_safe(&rel)? {
                gens.push(name);
            }
        }
    }
    gens.sort();
    let gen_id = gens.pop().ok_or_else(|| {
        ReaderError::MissingFile(format!(
            "no valid generation directory with manifest.json under '{}/v1'",
            root.path().display()
        ))
    })?;
    let rel = format!("v1/{gen_id}/manifest.json");
    Ok((ArchiveLayout::VersionedV1 { gen_id }, rel))
}

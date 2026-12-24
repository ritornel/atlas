use crate::AtlasFormatError;
use crate::caps::{
    MAX_MERKLE_DEPTH, MAX_SHARD_RAW_BYTES, MAX_SHARD_WIRE_BYTES, MAX_SHARDS_PER_NAMESPACE,
};

/// 4-byte ASCII magic prefix for every Atlas v1 sharded data file.
pub const RMA1_MAGIC: [u8; 4] = *b"RMA1";
/// Fixed `RMA1` header size in bytes (excluding inline Merkle proof).
pub const RMA1_HEADER_LEN: usize = 14;
/// Flag bit 0: shard payload is a single zstd frame.
pub const FLAG_ZSTD: u8 = 0x01;
/// Flag bit 1: shard payload uses the namespace zstd dictionary.
pub const FLAG_DICT: u8 = 0x02;

/// Domain separation prefix for Merkle leaf hashes.
pub const LEAF_DOMAIN: &[u8] = b"ritornel-atlas-v1-leaf\0";
/// Domain separation prefix for Merkle interior node hashes.
pub const NODE_DOMAIN: &[u8] = b"ritornel-atlas-v1-node\0";

/// Parsed 14-byte `RMA1` shard header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rma1Header {
    pub depth: u8,
    pub flags: u8,
    pub dict_id: u32,
    pub uncompressed_len: u32,
}

impl Rma1Header {
    /// Returns `true` when the zstd compression flag (bit 0) is set.
    pub const fn is_zstd(self) -> bool {
        (self.flags & FLAG_ZSTD) != 0
    }

    /// Returns `true` when the dictionary flag (bit 1) is set.
    pub const fn uses_dict(self) -> bool {
        (self.flags & FLAG_DICT) != 0
    }
}

/// A shard whose `RMA1` header and inline BLAKE3 Merkle proof have been verified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifiedRma1<'a> {
    pub header: Rma1Header,
    pub payload: &'a [u8],
}

/// Compute the domain-separated BLAKE3 leaf hash binding shard metadata and payload.
pub fn leaf_hash(
    ns_id: u16,
    shard_id: u32,
    flags: u8,
    dict_id: u32,
    uncompressed_len: u32,
    payload: &[u8],
) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(LEAF_DOMAIN);
    hasher.update(&ns_id.to_le_bytes());
    hasher.update(&shard_id.to_le_bytes());
    hasher.update(&[flags]);
    hasher.update(&dict_id.to_le_bytes());
    hasher.update(&uncompressed_len.to_le_bytes());
    hasher.update(payload);
    *hasher.finalize().as_bytes()
}

/// Compute the domain-separated BLAKE3 interior node hash over two child digests.
pub fn node_hash(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(NODE_DOMAIN);
    hasher.update(left);
    hasher.update(right);
    *hasher.finalize().as_bytes()
}

/// Complete power-of-two in-memory BLAKE3 Merkle tree for a single namespace.
#[derive(Debug, Clone)]
pub struct MerkleTree {
    levels: Vec<Vec<[u8; 32]>>,
    depth: u8,
}

impl MerkleTree {
    /// Build a Merkle tree from all `n_shards` leaf hashes (`n_shards` must be a
    /// power of two in `1..=1_048_576`).
    pub fn build(leaves: &[[u8; 32]]) -> Result<Self, AtlasFormatError> {
        let n = leaves.len();
        if n == 0 || !n.is_power_of_two() || n > MAX_SHARDS_PER_NAMESPACE as usize {
            return Err(AtlasFormatError::InvalidShardParams(format!(
                "Merkle leaf count {n} must be power of two in 1..={MAX_SHARDS_PER_NAMESPACE}"
            )));
        }
        let depth = n.trailing_zeros() as u8;
        let mut levels = Vec::with_capacity(usize::from(depth) + 1);
        levels.push(leaves.to_vec());

        while let Some(prev) = levels.last() {
            if prev.len() == 1 {
                break;
            }
            let mut next = Vec::with_capacity(prev.len() / 2);
            for [left, right] in prev.as_chunks().0 {
                next.push(node_hash(left, right));
            }
            levels.push(next);
        }

        Ok(Self { levels, depth })
    }

    /// Merkle root digest of the namespace.
    pub fn root(&self) -> [u8; 32] {
        self.levels
            .last()
            .and_then(|top| top.first())
            .copied()
            .unwrap_or([0u8; 32])
    }

    /// Tree depth (`0..=20`), equal to `log2(n_shards)`.
    pub const fn depth(&self) -> u8 {
        self.depth
    }

    /// Extract the bottom-to-top sibling proof (`depth` hashes) for `shard_id`.
    pub fn proof(&self, shard_id: u32) -> Result<Vec<[u8; 32]>, AtlasFormatError> {
        let n_shards = 1u32
            .checked_shl(u32::from(self.depth))
            .ok_or_else(|| AtlasFormatError::InvalidShardParams("depth overflow".into()))?;
        if shard_id >= n_shards {
            return Err(AtlasFormatError::InvalidShardParams(format!(
                "shard_id {shard_id} out of range 0..{n_shards}"
            )));
        }
        let mut siblings = Vec::with_capacity(usize::from(self.depth));
        let mut idx = shard_id as usize;
        for level in 0..usize::from(self.depth) {
            let sibling_idx = idx ^ 1;
            let hash = self
                .levels
                .get(level)
                .and_then(|row| row.get(sibling_idx))
                .copied()
                .ok_or_else(|| AtlasFormatError::InvalidShardParams("missing tree level".into()))?;
            siblings.push(hash);
            idx >>= 1;
        }
        Ok(siblings)
    }
}

/// Verify a bottom-to-top inline BLAKE3 Merkle proof against `expected_root`.
pub fn verify_merkle_proof(
    leaf: &[u8; 32],
    shard_id: u32,
    proof: &[[u8; 32]],
    expected_root: &[u8; 32],
) -> Result<(), AtlasFormatError> {
    if proof.len() > usize::from(MAX_MERKLE_DEPTH) {
        return Err(AtlasFormatError::InvalidRma1Header(format!(
            "Merkle proof depth {} exceeds {MAX_MERKLE_DEPTH}",
            proof.len()
        )));
    }
    let max_shards = 1u64 << proof.len();
    if u64::from(shard_id) >= max_shards {
        return Err(AtlasFormatError::InvalidShardParams(format!(
            "shard_id {shard_id} exceeds tree width {max_shards}"
        )));
    }

    let mut node = *leaf;
    for (level, sibling) in proof.iter().enumerate() {
        if ((shard_id >> level) & 1) == 0 {
            node = node_hash(&node, sibling);
        } else {
            node = node_hash(sibling, &node);
        }
    }
    if &node == expected_root {
        Ok(())
    } else {
        Err(AtlasFormatError::MerkleMismatch)
    }
}

/// Validate header invariants shared by both encoder and verifier.
fn validate_header_flags(
    depth: u8,
    flags: u8,
    dict_id: u32,
    uncompressed_len: u32,
) -> Result<(), AtlasFormatError> {
    if depth > MAX_MERKLE_DEPTH {
        return Err(AtlasFormatError::InvalidRma1Header(format!(
            "depth {depth} exceeds {MAX_MERKLE_DEPTH}"
        )));
    }
    if (flags & !(FLAG_ZSTD | FLAG_DICT)) != 0 {
        return Err(AtlasFormatError::InvalidRma1Header(format!(
            "reserved flag bits set: 0x{flags:02x}"
        )));
    }
    if (flags & FLAG_DICT) != 0 && (flags & FLAG_ZSTD) == 0 {
        return Err(AtlasFormatError::InvalidRma1Header(
            "dict flag set without zstd flag".into(),
        ));
    }
    if (flags & FLAG_DICT) == 0 && dict_id != 0 {
        return Err(AtlasFormatError::InvalidRma1Header(format!(
            "nonzero dict_id {dict_id} without dict flag"
        )));
    }
    if (flags & FLAG_DICT) != 0 && dict_id == 0 {
        return Err(AtlasFormatError::InvalidRma1Header(
            "zero dict_id with dict flag set".into(),
        ));
    }
    if uncompressed_len as usize > MAX_SHARD_RAW_BYTES {
        return Err(AtlasFormatError::InvalidRma1Header(format!(
            "uncompressed_len {uncompressed_len} exceeds {MAX_SHARD_RAW_BYTES}"
        )));
    }
    Ok(())
}

/// Encode a complete `RMA1` shard file (14-byte header + `depth * 32` B proof + payload).
pub fn encode_rma1_shard(
    flags: u8,
    dict_id: u32,
    uncompressed_len: u32,
    proof: &[[u8; 32]],
    payload: &[u8],
) -> Result<Vec<u8>, AtlasFormatError> {
    let depth = u8::try_from(proof.len())
        .map_err(|_| AtlasFormatError::InvalidRma1Header("proof length overflows u8".into()))?;
    validate_header_flags(depth, flags, dict_id, uncompressed_len)?;
    if (flags & FLAG_ZSTD) == 0 && payload.len() != uncompressed_len as usize {
        return Err(AtlasFormatError::InvalidRma1Header(format!(
            "uncompressed payload len {} != uncompressed_len {uncompressed_len}",
            payload.len()
        )));
    }

    let total_len = RMA1_HEADER_LEN
        .checked_add(proof.len() * 32)
        .and_then(|n| n.checked_add(payload.len()))
        .ok_or_else(|| AtlasFormatError::InvalidRma1Header("shard size overflow".into()))?;
    if total_len > MAX_SHARD_WIRE_BYTES {
        return Err(AtlasFormatError::WireCapExceeded {
            actual: total_len,
            max: MAX_SHARD_WIRE_BYTES,
        });
    }

    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(&RMA1_MAGIC);
    out.push(depth);
    out.push(flags);
    out.extend_from_slice(&dict_id.to_le_bytes());
    out.extend_from_slice(&uncompressed_len.to_le_bytes());
    for sibling in proof {
        out.extend_from_slice(sibling);
    }
    out.extend_from_slice(payload);
    Ok(out)
}

/// Verify an `RMA1` shard header and inline BLAKE3 Merkle proof strictly BEFORE
/// any decompression.
pub fn verify_rma1_shard<'a>(
    wire: &'a [u8],
    ns_id: u16,
    shard_id: u32,
    expected_depth: u8,
    expected_root: &[u8; 32],
    expected_dict_id: Option<u32>,
) -> Result<VerifiedRma1<'a>, AtlasFormatError> {
    if wire.len() > MAX_SHARD_WIRE_BYTES {
        return Err(AtlasFormatError::WireCapExceeded {
            actual: wire.len(),
            max: MAX_SHARD_WIRE_BYTES,
        });
    }
    if expected_depth > MAX_MERKLE_DEPTH {
        return Err(AtlasFormatError::InvalidRma1Header(format!(
            "expected_depth {expected_depth} exceeds {MAX_MERKLE_DEPTH}"
        )));
    }
    let header_and_proof_len = RMA1_HEADER_LEN + usize::from(expected_depth) * 32;
    if wire.len() < header_and_proof_len {
        return Err(AtlasFormatError::InvalidRma1Header(format!(
            "wire length {} shorter than header+proof {}",
            wire.len(),
            header_and_proof_len
        )));
    }

    let magic = wire
        .get(0..4)
        .ok_or_else(|| AtlasFormatError::InvalidRma1Header("missing magic".into()))?;
    if magic != RMA1_MAGIC {
        return Err(AtlasFormatError::InvalidRma1Header("bad magic".into()));
    }
    let depth = wire[4];
    if depth != expected_depth {
        return Err(AtlasFormatError::InvalidRma1Header(format!(
            "depth {depth} != expected {expected_depth}"
        )));
    }
    let flags = wire[5];
    let dict_id_bytes: [u8; 4] = wire[6..10]
        .try_into()
        .map_err(|_| AtlasFormatError::InvalidRma1Header("truncated dict_id".into()))?;
    let dict_id = u32::from_le_bytes(dict_id_bytes);
    let uncomp_bytes: [u8; 4] = wire[10..14]
        .try_into()
        .map_err(|_| AtlasFormatError::InvalidRma1Header("truncated uncompressed_len".into()))?;
    let uncompressed_len = u32::from_le_bytes(uncomp_bytes);

    validate_header_flags(depth, flags, dict_id, uncompressed_len)?;
    if (flags & FLAG_DICT) != 0 && Some(dict_id) != expected_dict_id {
        return Err(AtlasFormatError::InvalidRma1Header(format!(
            "header dict_id {dict_id} != manifest dict_id {expected_dict_id:?}"
        )));
    }

    let proof_slice = &wire[RMA1_HEADER_LEN..header_and_proof_len];
    let payload = &wire[header_and_proof_len..];

    let siblings = proof_slice.as_chunks::<32>().0;

    let leaf = leaf_hash(ns_id, shard_id, flags, dict_id, uncompressed_len, payload);
    verify_merkle_proof(&leaf, shard_id, siblings, expected_root)?;

    if (flags & FLAG_ZSTD) == 0 && payload.len() != uncompressed_len as usize {
        return Err(AtlasFormatError::ZstdLengthMismatch {
            expected: uncompressed_len as usize,
            actual: payload.len(),
        });
    }

    Ok(VerifiedRma1 {
        header: Rma1Header {
            depth,
            flags,
            dict_id,
            uncompressed_len,
        },
        payload,
    })
}

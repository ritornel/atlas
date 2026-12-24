use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use base64::Engine;
use base64::alphabet::STANDARD as B64_ALPHABET;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::de::{DeserializeOwned, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};

use crate::AtlasFormatError;
use crate::caps::{
    ATLAS_UNICODE_VERSION, CLIENT_MAX_SCHEMA, MAX_CONTROL_BYTES, MAX_DICT_RAW_BYTES,
    MAX_DICT_WIRE_BYTES, MAX_JSON_DEPTH, MAX_LATEST_SIGNATURES, MAX_LATEST_SPAN_SECS,
    MAX_MANIFEST_BYTES, MAX_MERKLE_DEPTH, MAX_META_BLOB_RAW_BYTES, MAX_META_BLOB_WIRE_BYTES,
    MAX_ROOT_KEYS, MAX_ROOT_SIGNATURES, MAX_SHARDS_PER_NAMESPACE,
};
use crate::registry::NamespaceId;

/// Domain separation prefix for key ID derivation.
pub const KEYID_DOMAIN: &[u8] = b"ritornel-atlas-v1-keyid\0";
/// Domain separation prefix for `/v1/root.json` and `/v1/root/{v}.json`.
pub const ROOT_DOMAIN: &[u8] = b"ritornel-atlas-v1-root\0";
/// Domain separation prefix for `/v1/latest.json`.
pub const LATEST_DOMAIN: &[u8] = b"ritornel-atlas-v1-latest\0";

const STRICT_B64: GeneralPurpose = GeneralPurpose::new(
    &B64_ALPHABET,
    GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(false)
        .with_decode_padding_mode(DecodePaddingMode::RequireCanonical),
);

/// Decode strict non-malleable standard Base64 (canonical padding, zero trailing bits).
pub fn decode_strict_base64(input: &str) -> Result<Vec<u8>, AtlasFormatError> {
    STRICT_B64
        .decode(input)
        .map_err(|e| AtlasFormatError::InvalidBase64(e.to_string()))
}

/// Encode bytes as canonical standard Base64.
pub fn encode_strict_base64(bytes: &[u8]) -> String {
    STRICT_B64.encode(bytes)
}

/// Compute the 16-lowercase-hex-char `key_id` for a 32-byte Ed25519 public key.
pub fn compute_key_id(pubkey_32: &[u8; 32]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(KEYID_DOMAIN);
    hasher.update(pubkey_32);
    let hash = hasher.finalize();
    hex::encode(&hash.as_bytes()[..8])
}

/// Validate a generation ID against `^[0-9]{4}-[0-9]{2}(-[1-9][0-9]*)?$`.
pub fn validate_generation_id(gen_id: &str) -> Result<(), AtlasFormatError> {
    let b = gen_id.as_bytes();
    let bad = || AtlasFormatError::InvalidGenerationId(gen_id.to_string());
    if b.len() < 7 {
        return Err(bad());
    }
    if !(b[0].is_ascii_digit()
        && b[1].is_ascii_digit()
        && b[2].is_ascii_digit()
        && b[3].is_ascii_digit()
        && b[4] == b'-'
        && b[5].is_ascii_digit()
        && b[6].is_ascii_digit())
    {
        return Err(bad());
    }
    if b.len() == 7 {
        return Ok(());
    }
    if b[7] != b'-' || b.len() == 8 {
        return Err(bad());
    }
    let suffix = &b[8..];
    if !matches!(suffix[0], b'1'..=b'9') || !suffix[1..].iter().all(u8::is_ascii_digit) {
        return Err(bad());
    }
    Ok(())
}

/// Validate a 64-lowercase-ASCII-hex BLAKE3 digest string and decode it.
pub fn validate_blake3_hex(s: &str) -> Result<[u8; 32], AtlasFormatError> {
    if s.len() != 64
        || !s
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(AtlasFormatError::InvalidHex(format!(
            "expected 64 lowercase hex chars, got '{s}'"
        )));
    }
    let raw = hex::decode(s).map_err(|e| AtlasFormatError::InvalidHex(e.to_string()))?;
    raw.try_into()
        .map_err(|_| AtlasFormatError::InvalidHex("decoded hash length != 32".into()))
}

/// Validate a logical manifest blob label against `^[a-z0-9_]{1,64}$`.
pub fn validate_blob_label(label: &str) -> Result<(), AtlasFormatError> {
    if label.is_empty()
        || label.len() > 64
        || !label
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_'))
    {
        return Err(AtlasFormatError::InvalidBlobLabel(label.to_string()));
    }
    Ok(())
}

/// Parse a canonical non-zero-padded base-10 `namespaces` map key (`^[1-9][0-9]*$`)
/// into a nonzero `u16`.
pub fn parse_canonical_ns_id(key: &str) -> Result<u16, AtlasFormatError> {
    let bytes = key.as_bytes();
    if bytes.is_empty()
        || !matches!(bytes[0], b'1'..=b'9')
        || !bytes[1..].iter().all(u8::is_ascii_digit)
    {
        return Err(AtlasFormatError::InvalidNamespaceKey(key.to_string()));
    }
    key.parse::<u16>()
        .map_err(|_| AtlasFormatError::InvalidNamespaceKey(key.to_string()))
}

struct NoDupKeysSeed {
    depth: usize,
    max_depth: usize,
}

impl<'de> DeserializeSeed<'de> for NoDupKeysSeed {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        if self.depth > self.max_depth {
            return Err(serde::de::Error::custom(format!(
                "depth_exceeded:{}",
                self.max_depth
            )));
        }
        deserializer.deserialize_any(NoDupKeysVisitor {
            depth: self.depth,
            max_depth: self.max_depth,
        })
    }
}

struct NoDupKeysVisitor {
    depth: usize,
    max_depth: usize,
}

impl<'de> Visitor<'de> for NoDupKeysVisitor {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("valid JSON with unique object keys")
    }

    fn visit_bool<E>(self, _: bool) -> Result<(), E> {
        Ok(())
    }
    fn visit_i64<E>(self, _: i64) -> Result<(), E> {
        Ok(())
    }
    fn visit_u64<E>(self, _: u64) -> Result<(), E> {
        Ok(())
    }
    fn visit_f64<E>(self, _: f64) -> Result<(), E> {
        Ok(())
    }
    fn visit_str<E>(self, _: &str) -> Result<(), E> {
        Ok(())
    }
    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<(), A::Error>
    where
        A: SeqAccess<'de>,
    {
        while seq
            .next_element_seed(NoDupKeysSeed {
                depth: self.depth + 1,
                max_depth: self.max_depth,
            })?
            .is_some()
        {}
        Ok(())
    }

    fn visit_map<A>(self, mut map: A) -> Result<(), A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut seen = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !seen.insert(key.clone()) {
                return Err(serde::de::Error::custom(format!("duplicate_key:{key}")));
            }
            map.next_value_seed(NoDupKeysSeed {
                depth: self.depth + 1,
                max_depth: self.max_depth,
            })?;
        }
        Ok(())
    }
}

/// Strictly validate UTF-8 JSON bytes against duplicate object keys (recursively
/// across nested objects and arrays), nesting depth `<= max_depth`, and trailing
/// data, then deserialize into `T`.
pub fn parse_strict_json<T: DeserializeOwned>(
    bytes: &[u8],
    max_depth: usize,
) -> Result<T, AtlasFormatError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|e| AtlasFormatError::InvalidJson(format!("invalid UTF-8: {e}")))?;
    let mut de = serde_json::Deserializer::from_str(text);
    NoDupKeysSeed {
        depth: 0,
        max_depth,
    }
    .deserialize(&mut de)
    .map_err(|e| {
        let msg = e.to_string();
        if let Some(rest) = msg.split("duplicate_key:").nth(1) {
            AtlasFormatError::DuplicateJsonKey(rest.to_string())
        } else if msg.contains("depth_exceeded:") {
            AtlasFormatError::JsonDepthExceeded(max_depth)
        } else {
            AtlasFormatError::InvalidJson(msg)
        }
    })?;
    de.end()
        .map_err(|e| AtlasFormatError::InvalidJson(e.to_string()))?;
    serde_json::from_str(text).map_err(|e| AtlasFormatError::InvalidJson(e.to_string()))
}

// --- Control plane JSON types (`root.json`, `latest.json`) ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignatureEntry {
    pub key_id: String,
    pub sig_b64: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedJson {
    pub payload_b64: String,
    pub signatures: Vec<SignatureEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootKeyEntry {
    pub key_id: String,
    pub pubkey_b64: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootPayload {
    pub root_version: u32,
    pub root_threshold: usize,
    pub root_keys: Vec<RootKeyEntry>,
    pub published_at_unix: i64,
    pub expires_at_unix: i64,
    pub min_pointer_seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LatestPayload {
    pub pointer_seq: u64,
    pub generation_id: String,
    pub manifest_blake3: String,
    pub published_at_unix: i64,
    pub expires_at_unix: i64,
    pub min_client_schema: u32,
}

fn validate_root_keys(
    root: &RootPayload,
) -> Result<HashMap<String, ([u8; 32], VerifyingKey)>, AtlasFormatError> {
    if root.root_threshold == 0
        || root.root_keys.is_empty()
        || root.root_keys.len() > MAX_ROOT_KEYS
        || root.root_threshold > root.root_keys.len()
    {
        return Err(AtlasFormatError::InvalidSignature(
            "invalid root_threshold or root_keys count".into(),
        ));
    }
    if root.expires_at_unix <= root.published_at_unix {
        return Err(AtlasFormatError::InvalidSignature(
            "root expires_at_unix must exceed published_at_unix".into(),
        ));
    }

    let mut auth = HashMap::with_capacity(root.root_keys.len());
    let mut seen_pubkeys = HashSet::with_capacity(root.root_keys.len());
    for entry in &root.root_keys {
        let pk_vec = decode_strict_base64(&entry.pubkey_b64)?;
        let pk_arr: [u8; 32] = pk_vec
            .try_into()
            .map_err(|_| AtlasFormatError::InvalidSignature("pubkey length != 32".into()))?;
        let expected_id = compute_key_id(&pk_arr);
        if expected_id != entry.key_id {
            return Err(AtlasFormatError::InvalidSignature(format!(
                "key_id {} does not match recomputed {expected_id}",
                entry.key_id
            )));
        }
        if !seen_pubkeys.insert(pk_arr) {
            return Err(AtlasFormatError::InvalidSignature(
                "duplicate public key in root_keys".into(),
            ));
        }
        let vk = VerifyingKey::from_bytes(&pk_arr)
            .map_err(|e| AtlasFormatError::InvalidSignature(e.to_string()))?;
        if auth.insert(expected_id, (pk_arr, vk)).is_some() {
            return Err(AtlasFormatError::InvalidSignature(
                "duplicate key_id in root_keys".into(),
            ));
        }
    }
    Ok(auth)
}

fn count_verified_quorum(
    signatures: &[SignatureEntry],
    digest: &[u8; 32],
    auth_keys: &HashMap<String, ([u8; 32], VerifyingKey)>,
) -> Result<usize, AtlasFormatError> {
    let mut seen_sig_ids = HashSet::with_capacity(signatures.len());
    let mut verified_pubkeys = HashSet::new();

    for entry in signatures {
        if !seen_sig_ids.insert(entry.key_id.as_str()) {
            return Err(AtlasFormatError::InvalidSignature(format!(
                "duplicate key_id in signatures: {}",
                entry.key_id
            )));
        }
        let sig_vec = decode_strict_base64(&entry.sig_b64)?;
        let sig_arr: [u8; 64] = sig_vec
            .try_into()
            .map_err(|_| AtlasFormatError::InvalidSignature("signature length != 64".into()))?;
        let sig = Signature::from_bytes(&sig_arr);
        if let Some((pk_arr, vk)) = auth_keys.get(&entry.key_id) {
            vk.verify_strict(digest, &sig)
                .map_err(|e| AtlasFormatError::InvalidSignature(e.to_string()))?;
            verified_pubkeys.insert(*pk_arr);
        }
    }
    Ok(verified_pubkeys.len())
}

/// Verify an offline-signed `/v1/latest.json` envelope against `active_root`.
pub fn verify_signed_latest(
    bytes: &[u8],
    active_root: &RootPayload,
) -> Result<LatestPayload, AtlasFormatError> {
    if bytes.len() > MAX_CONTROL_BYTES {
        return Err(AtlasFormatError::WireCapExceeded {
            actual: bytes.len(),
            max: MAX_CONTROL_BYTES,
        });
    }
    let auth_keys = validate_root_keys(active_root)?;
    let env: SignedJson = parse_strict_json(bytes, MAX_JSON_DEPTH)?;
    if env.signatures.is_empty() || env.signatures.len() > MAX_LATEST_SIGNATURES {
        return Err(AtlasFormatError::InvalidSignature(format!(
            "latest.json signature count {} outside 1..={MAX_LATEST_SIGNATURES}",
            env.signatures.len()
        )));
    }
    let payload_bytes = decode_strict_base64(&env.payload_b64)?;

    let mut hasher = blake3::Hasher::new();
    hasher.update(LATEST_DOMAIN);
    hasher.update(&payload_bytes);
    let digest = *hasher.finalize().as_bytes();

    let verified = count_verified_quorum(&env.signatures, &digest, &auth_keys)?;
    if verified < active_root.root_threshold {
        return Err(AtlasFormatError::InvalidSignature(format!(
            "quorum not met: {verified} < {}",
            active_root.root_threshold
        )));
    }

    let payload: LatestPayload = parse_strict_json(&payload_bytes, MAX_JSON_DEPTH)?;
    validate_generation_id(&payload.generation_id)?;
    validate_blake3_hex(&payload.manifest_blake3)?;
    if payload.min_client_schema > CLIENT_MAX_SCHEMA {
        return Err(AtlasFormatError::InvalidManifest(format!(
            "unsupported min_client_schema {}",
            payload.min_client_schema
        )));
    }
    let span = payload
        .expires_at_unix
        .checked_sub(payload.published_at_unix)
        .ok_or_else(|| AtlasFormatError::InvalidManifest("timestamp overflow".into()))?;
    if span <= 0 || span > MAX_LATEST_SPAN_SECS {
        return Err(AtlasFormatError::InvalidManifest(format!(
            "latest.json lifetime span {span}s outside 1..={MAX_LATEST_SPAN_SECS}s"
        )));
    }
    Ok(payload)
}

/// Verify a signed `/v1/root.json` or `/v1/root/{v}.json` document.
///
/// When `prev_root` is `Some`, enforces dual-quorum rotation (`prev` AND `cand`),
/// `cand.root_version == prev.root_version + 1`, and non-regressing `min_pointer_seq`.
pub fn verify_signed_root(
    bytes: &[u8],
    prev_root: Option<&RootPayload>,
) -> Result<(RootPayload, Vec<u8>, [u8; 32]), AtlasFormatError> {
    if bytes.len() > MAX_CONTROL_BYTES {
        return Err(AtlasFormatError::WireCapExceeded {
            actual: bytes.len(),
            max: MAX_CONTROL_BYTES,
        });
    }
    let env: SignedJson = parse_strict_json(bytes, MAX_JSON_DEPTH)?;
    if env.signatures.is_empty() || env.signatures.len() > MAX_ROOT_SIGNATURES {
        return Err(AtlasFormatError::InvalidSignature(format!(
            "root signature count {} outside 1..={MAX_ROOT_SIGNATURES}",
            env.signatures.len()
        )));
    }
    let payload_bytes = decode_strict_base64(&env.payload_b64)?;
    let cand: RootPayload = parse_strict_json(&payload_bytes, MAX_JSON_DEPTH)?;
    let cand_keys = validate_root_keys(&cand)?;

    let mut hasher = blake3::Hasher::new();
    hasher.update(ROOT_DOMAIN);
    hasher.update(&payload_bytes);
    let digest = *hasher.finalize().as_bytes();

    if let Some(prev) = prev_root {
        let expected_v = prev
            .root_version
            .checked_add(1)
            .ok_or_else(|| AtlasFormatError::InvalidSignature("root_version overflow".into()))?;
        if cand.root_version != expected_v {
            return Err(AtlasFormatError::InvalidSignature(format!(
                "expected root_version {expected_v}, got {}",
                cand.root_version
            )));
        }
        if cand.min_pointer_seq < prev.min_pointer_seq {
            return Err(AtlasFormatError::InvalidSignature(
                "root rotation regressed min_pointer_seq".into(),
            ));
        }
        let prev_keys = validate_root_keys(prev)?;
        let prev_ok = count_verified_quorum(&env.signatures, &digest, &prev_keys)?;
        if prev_ok < prev.root_threshold {
            return Err(AtlasFormatError::InvalidSignature(format!(
                "previous root quorum not met: {prev_ok} < {}",
                prev.root_threshold
            )));
        }
    }

    let cand_ok = count_verified_quorum(&env.signatures, &digest, &cand_keys)?;
    if cand_ok < cand.root_threshold {
        return Err(AtlasFormatError::InvalidSignature(format!(
            "candidate root quorum not met: {cand_ok} < {}",
            cand.root_threshold
        )));
    }

    let payload_hash = *blake3::hash(&payload_bytes).as_bytes();
    Ok((cand, payload_bytes, payload_hash))
}

// --- Generation manifest types (`manifest.json`) ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DictMeta {
    pub blake3: String,
    pub dict_id: u32,
    pub wire_bytes: usize,
    pub raw_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamespaceMeta {
    pub n_shards: u32,
    pub depth: u8,
    pub merkle_root: String,
    pub dict: Option<DictMeta>,
    #[serde(default)]
    pub optional: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlobMeta {
    pub blake3: String,
    pub wire_bytes: usize,
    pub raw_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangedInGenMeta {
    pub blake3: String,
    pub wire_bytes: usize,
    pub raw_bytes: usize,
    pub algo: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema_version: u32,
    pub generation_id: String,
    pub unicode_version: String,
    pub created_at_unix: i64,
    pub namespaces: BTreeMap<String, NamespaceMeta>,
    pub blobs: BTreeMap<String, BlobMeta>,
    pub changed_in_gen: Option<ChangedInGenMeta>,
}

impl Manifest {
    /// Parse and strictly validate a `manifest.json` buffer (`<= 256 KiB`,
    /// duplicate-key rejection, canonical namespace keys, unknown optional vs
    /// required namespace gating, and per-class metadata bounds).
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, AtlasFormatError> {
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(AtlasFormatError::WireCapExceeded {
                actual: bytes.len(),
                max: MAX_MANIFEST_BYTES,
            });
        }
        let manifest: Self = parse_strict_json(bytes, MAX_JSON_DEPTH)?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Validate all structural invariants of this manifest.
    pub fn validate(&self) -> Result<(), AtlasFormatError> {
        if self.schema_version != CLIENT_MAX_SCHEMA {
            return Err(AtlasFormatError::InvalidManifest(format!(
                "unsupported schema_version {} (expected {CLIENT_MAX_SCHEMA})",
                self.schema_version
            )));
        }
        validate_generation_id(&self.generation_id)?;
        if self.unicode_version != ATLAS_UNICODE_VERSION {
            return Err(AtlasFormatError::InvalidManifest(format!(
                "unsupported unicode_version '{}' (expected '{ATLAS_UNICODE_VERSION}')",
                self.unicode_version
            )));
        }

        let mut seen_ns_ids = HashSet::with_capacity(self.namespaces.len());
        for (raw_key, meta) in &self.namespaces {
            let ns_id = parse_canonical_ns_id(raw_key)?;
            if !seen_ns_ids.insert(ns_id) {
                return Err(AtlasFormatError::InvalidNamespaceKey(raw_key.clone()));
            }
            if NamespaceId::from_u16(ns_id).is_none() && !meta.optional {
                return Err(AtlasFormatError::UnknownRequiredNamespace(ns_id));
            }
            if !meta.n_shards.is_power_of_two()
                || meta.n_shards == 0
                || meta.n_shards > MAX_SHARDS_PER_NAMESPACE
            {
                return Err(AtlasFormatError::InvalidNamespaceMeta(format!(
                    "ns {ns_id}: invalid n_shards {}",
                    meta.n_shards
                )));
            }
            if meta.depth > MAX_MERKLE_DEPTH || (1u32 << meta.depth) != meta.n_shards {
                return Err(AtlasFormatError::InvalidNamespaceMeta(format!(
                    "ns {ns_id}: depth {} inconsistent with n_shards {}",
                    meta.depth, meta.n_shards
                )));
            }
            validate_blake3_hex(&meta.merkle_root)?;
            if let Some(dict) = &meta.dict {
                validate_blake3_hex(&dict.blake3)?;
                if dict.dict_id == 0 {
                    return Err(AtlasFormatError::InvalidNamespaceMeta(format!(
                        "ns {ns_id}: dict_id must be nonzero"
                    )));
                }
                if dict.wire_bytes == 0 || dict.wire_bytes > MAX_DICT_WIRE_BYTES {
                    return Err(AtlasFormatError::InvalidNamespaceMeta(format!(
                        "ns {ns_id}: dict wire_bytes {} out of range",
                        dict.wire_bytes
                    )));
                }
                if dict.raw_bytes == 0 || dict.raw_bytes > MAX_DICT_RAW_BYTES {
                    return Err(AtlasFormatError::InvalidNamespaceMeta(format!(
                        "ns {ns_id}: dict raw_bytes {} out of range",
                        dict.raw_bytes
                    )));
                }
            }
        }

        for (label, blob) in &self.blobs {
            validate_blob_label(label)?;
            validate_blake3_hex(&blob.blake3)?;
            if blob.wire_bytes == 0 || blob.wire_bytes > MAX_META_BLOB_WIRE_BYTES {
                return Err(AtlasFormatError::InvalidManifest(format!(
                    "blob '{label}': wire_bytes {} out of range",
                    blob.wire_bytes
                )));
            }
            if blob.raw_bytes > MAX_META_BLOB_RAW_BYTES {
                return Err(AtlasFormatError::InvalidManifest(format!(
                    "blob '{label}': raw_bytes {} out of range",
                    blob.raw_bytes
                )));
            }
        }

        if let Some(cig) = &self.changed_in_gen {
            validate_blake3_hex(&cig.blake3)?;
            if cig.wire_bytes == 0
                || cig.wire_bytes > MAX_META_BLOB_WIRE_BYTES
                || cig.raw_bytes > MAX_META_BLOB_RAW_BYTES
            {
                return Err(AtlasFormatError::InvalidManifest(
                    "changed_in_gen blob size out of range".into(),
                ));
            }
        }

        Ok(())
    }

    /// Look up metadata for a known compiled-in namespace.
    pub fn namespace(&self, ns: NamespaceId) -> Option<&NamespaceMeta> {
        self.namespaces.get(&ns.as_u16().to_string())
    }

    /// Return all known compiled-in namespaces present in this manifest.
    pub fn known_namespaces(&self) -> Vec<(NamespaceId, &NamespaceMeta)> {
        let mut out = Vec::new();
        for (k, meta) in &self.namespaces {
            if let Ok(id) = parse_canonical_ns_id(k)
                && let Some(ns) = NamespaceId::from_u16(id)
            {
                out.push((ns, meta));
            }
        }
        out.sort_by_key(|(ns, _)| *ns);
        out
    }

    /// Decode the 32-byte Merkle root for a known namespace if present.
    pub fn merkle_root_bytes(&self, ns: NamespaceId) -> Result<Option<[u8; 32]>, AtlasFormatError> {
        match self.namespace(ns) {
            Some(meta) => Ok(Some(validate_blake3_hex(&meta.merkle_root)?)),
            None => Ok(None),
        }
    }
}

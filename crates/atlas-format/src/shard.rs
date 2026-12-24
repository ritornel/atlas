use serde::Serialize;

use crate::AtlasFormatError;
use crate::caps::{
    MAX_JSON_DEPTH, MAX_KEY_BYTES_PARSE, MAX_OVERFLOW_PAGES, MAX_OVERFLOW_RAW_BYTES,
    MAX_RECORDS_PER_SHARD, MAX_SHARD_RAW_BYTES,
};
use crate::codec::{ObjectClass, decode_verified_blob};
use crate::manifest::{parse_strict_json, validate_blake3_hex};
use crate::registry::shard_id;

/// Inline shard record payload (`record_kind == 0`).
pub const RECORD_KIND_INLINE: u8 = 0;
/// Overflow blob stub JSON (`record_kind == 1`).
pub const RECORD_KIND_OVERFLOW: u8 = 1;

/// Discriminant for shard records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RecordKind {
    Inline = RECORD_KIND_INLINE,
    Overflow = RECORD_KIND_OVERFLOW,
}

impl RecordKind {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            RECORD_KIND_INLINE => Some(Self::Inline),
            RECORD_KIND_OVERFLOW => Some(Self::Overflow),
            _ => None,
        }
    }
}

/// Borrowed view of one framed record inside a decompressed shard payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShardRecord<'a> {
    pub key: &'a [u8],
    pub kind: RecordKind,
    pub body: &'a [u8],
}

/// Encode strictly ascending, unique records into a shard payload.
///
/// If `shard_check` is `Some((expected_sid, n_shards))`, verifies every key maps
/// to `expected_sid`.
pub fn encode_sorted_records<'a, I>(
    records: I,
    shard_check: Option<(u32, u32)>,
) -> Result<Vec<u8>, AtlasFormatError>
where
    I: IntoIterator<Item = ShardRecord<'a>>,
{
    let mut out = Vec::new();
    let mut prev_key: Option<&[u8]> = None;
    let mut count = 0usize;

    for rec in records {
        count += 1;
        if count > MAX_RECORDS_PER_SHARD {
            return Err(AtlasFormatError::InvalidFraming(format!(
                "record count exceeds {MAX_RECORDS_PER_SHARD}"
            )));
        }
        if rec.key.is_empty() || rec.key.len() > MAX_KEY_BYTES_PARSE {
            return Err(AtlasFormatError::InvalidFraming(format!(
                "key length {} outside 1..={MAX_KEY_BYTES_PARSE}",
                rec.key.len()
            )));
        }
        if let Some(prev) = prev_key
            && rec.key <= prev
        {
            return Err(AtlasFormatError::InvalidFraming(
                "shard keys must be strictly ascending and unique".into(),
            ));
        }
        if let Some((expected_sid, n_shards)) = shard_check {
            let actual_sid = shard_id(rec.key, n_shards)?;
            if actual_sid != expected_sid {
                return Err(AtlasFormatError::InvalidFraming(format!(
                    "key hashes to shard {actual_sid}, expected {expected_sid}"
                )));
            }
        }
        let key_len = u16::try_from(rec.key.len())
            .map_err(|_| AtlasFormatError::InvalidFraming("key length overflows u16".into()))?;
        let body_len = u32::try_from(rec.body.len())
            .map_err(|_| AtlasFormatError::InvalidFraming("body length overflows u32".into()))?;

        let new_len = out
            .len()
            .checked_add(2 + rec.key.len() + 1 + 4 + rec.body.len())
            .ok_or_else(|| AtlasFormatError::InvalidFraming("payload length overflow".into()))?;
        if new_len > MAX_SHARD_RAW_BYTES {
            return Err(AtlasFormatError::InvalidFraming(format!(
                "shard payload length {new_len} exceeds {MAX_SHARD_RAW_BYTES}"
            )));
        }

        out.extend_from_slice(&key_len.to_le_bytes());
        out.extend_from_slice(rec.key);
        out.push(rec.kind as u8);
        out.extend_from_slice(&body_len.to_le_bytes());
        out.extend_from_slice(rec.body);
        prev_key = Some(rec.key);
    }

    Ok(out)
}

/// Parse and strictly validate all records in a decompressed shard payload.
pub fn parse_shard_records<'a>(
    payload: &'a [u8],
    shard_check: Option<(u32, u32)>,
) -> Result<Vec<ShardRecord<'a>>, AtlasFormatError> {
    let mut records = Vec::new();
    scan_shard_payload(payload, shard_check, |rec| {
        records.push(rec);
    })?;
    Ok(records)
}

/// Linearly scan a decompressed shard payload for `target_key` without parsing
/// JSON for non-matching records, while enforcing complete framing integrity.
pub fn lookup_record<'a>(
    payload: &'a [u8],
    target_key: &[u8],
    expected_shard_id: u32,
    n_shards: u32,
) -> Result<Option<ShardRecord<'a>>, AtlasFormatError> {
    let mut found = None;
    scan_shard_payload(payload, Some((expected_shard_id, n_shards)), |rec| {
        if rec.key == target_key {
            found = Some(rec);
        }
    })?;
    Ok(found)
}

fn scan_shard_payload<'a, F>(
    payload: &'a [u8],
    shard_check: Option<(u32, u32)>,
    mut on_record: F,
) -> Result<(), AtlasFormatError>
where
    F: FnMut(ShardRecord<'a>),
{
    if payload.len() > MAX_SHARD_RAW_BYTES {
        return Err(AtlasFormatError::InvalidFraming(format!(
            "payload len {} exceeds {MAX_SHARD_RAW_BYTES}",
            payload.len()
        )));
    }
    let mut offset = 0usize;
    let mut prev_key: Option<&[u8]> = None;
    let mut count = 0usize;

    while offset < payload.len() {
        count += 1;
        if count > MAX_RECORDS_PER_SHARD {
            return Err(AtlasFormatError::InvalidFraming(format!(
                "record count exceeds {MAX_RECORDS_PER_SHARD}"
            )));
        }

        let key_len_end = offset
            .checked_add(2)
            .ok_or_else(|| AtlasFormatError::InvalidFraming("offset overflow".into()))?;
        let key_len_bytes: [u8; 2] = payload
            .get(offset..key_len_end)
            .ok_or_else(|| AtlasFormatError::InvalidFraming("truncated key_len".into()))?
            .try_into()
            .map_err(|_| AtlasFormatError::InvalidFraming("bad key_len".into()))?;
        let key_len = usize::from(u16::from_le_bytes(key_len_bytes));
        if key_len == 0 || key_len > MAX_KEY_BYTES_PARSE {
            return Err(AtlasFormatError::InvalidFraming(format!(
                "key_len {key_len} outside 1..={MAX_KEY_BYTES_PARSE}"
            )));
        }

        let key_end = key_len_end
            .checked_add(key_len)
            .ok_or_else(|| AtlasFormatError::InvalidFraming("offset overflow".into()))?;
        let key = payload
            .get(key_len_end..key_end)
            .ok_or_else(|| AtlasFormatError::InvalidFraming("truncated key_bytes".into()))?;

        if let Some(prev) = prev_key
            && key <= prev
        {
            return Err(AtlasFormatError::InvalidFraming(
                "unsorted or duplicate shard key".into(),
            ));
        }

        if let Some((expected_sid, n_shards)) = shard_check {
            let actual_sid = shard_id(key, n_shards)?;
            if actual_sid != expected_sid {
                return Err(AtlasFormatError::InvalidFraming(format!(
                    "key assigned to shard {actual_sid}, expected {expected_sid}"
                )));
            }
        }

        let kind_byte = *payload
            .get(key_end)
            .ok_or_else(|| AtlasFormatError::InvalidFraming("truncated record_kind".into()))?;
        let kind = RecordKind::from_u8(kind_byte).ok_or_else(|| {
            AtlasFormatError::InvalidFraming(format!("invalid record_kind {kind_byte}"))
        })?;

        let body_len_start = key_end + 1;
        let body_len_end = body_len_start
            .checked_add(4)
            .ok_or_else(|| AtlasFormatError::InvalidFraming("offset overflow".into()))?;
        let body_len_bytes: [u8; 4] = payload
            .get(body_len_start..body_len_end)
            .ok_or_else(|| AtlasFormatError::InvalidFraming("truncated body_len".into()))?
            .try_into()
            .map_err(|_| AtlasFormatError::InvalidFraming("bad body_len".into()))?;
        let body_len = u32::from_le_bytes(body_len_bytes) as usize;

        let body_end = body_len_end
            .checked_add(body_len)
            .ok_or_else(|| AtlasFormatError::InvalidFraming("offset overflow".into()))?;
        let body = payload
            .get(body_len_end..body_end)
            .ok_or_else(|| AtlasFormatError::InvalidFraming("truncated body_bytes".into()))?;

        on_record(ShardRecord { key, kind, body });
        prev_key = Some(key);
        offset = body_end;
    }

    if offset != payload.len() {
        return Err(AtlasFormatError::InvalidFraming(
            "trailing bytes after final record".into(),
        ));
    }
    Ok(())
}

/// Parsed overflow reference stub (`record_kind == 1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverflowStub {
    /// Single content-addressed zstd blob (`<= 16 MiB` decompressed).
    Single {
        blake3: [u8; 32],
        blake3_hex: String,
        raw_bytes: usize,
    },
    /// Ordered sequence of `1..=16` content-addressed zstd pages (`<= 1 MiB` each,
    /// `<= 16 MiB` aggregate).
    Chunked {
        pages: Vec<([u8; 32], String)>,
        raw_bytes: usize,
    },
}

#[derive(Debug, Serialize)]
struct SingleOverflowJson<'a> {
    b: &'a str,
    n: usize,
}

#[derive(Debug, Serialize)]
struct ChunkedOverflowJson<'a> {
    p: Vec<&'a str>,
    n: usize,
}

/// Strictly parse and validate an overflow stub JSON payload (`record_kind == 1`).
///
/// Enforces duplicate-key rejection, unknown-field rejection, presence-sensitive
/// strict XOR between `"b"` and `"p"` (rejecting e.g. `{"b":"...","p":null}`),
/// `1 <= n <= 16 MiB`, valid 64-char lowercase hex hashes, and `1 <= p.len() <= 16`.
pub fn parse_overflow_stub(bytes: &[u8]) -> Result<OverflowStub, AtlasFormatError> {
    let val: serde_json::Value = parse_strict_json(bytes, MAX_JSON_DEPTH)?;
    let obj = val.as_object().ok_or_else(|| {
        AtlasFormatError::InvalidOverflowStub("overflow stub must be a JSON object".into())
    })?;

    for key in obj.keys() {
        if key != "b" && key != "p" && key != "n" {
            return Err(AtlasFormatError::InvalidOverflowStub(format!(
                "unknown field '{key}' in overflow stub"
            )));
        }
    }

    let seen_b = obj.contains_key("b");
    let seen_p = obj.contains_key("p");
    if seen_b && seen_p {
        return Err(AtlasFormatError::InvalidOverflowStub(
            "overflow stub must not contain both 'b' and 'p'".into(),
        ));
    }
    if !seen_b && !seen_p {
        return Err(AtlasFormatError::InvalidOverflowStub(
            "overflow stub must contain either 'b' or 'p'".into(),
        ));
    }

    let n = obj
        .get("n")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| {
            AtlasFormatError::InvalidOverflowStub(
                "overflow stub requires non-negative integer field 'n'".into(),
            )
        })?;
    if n == 0 || n > MAX_OVERFLOW_RAW_BYTES as u64 {
        return Err(AtlasFormatError::InvalidOverflowStub(format!(
            "overflow raw byte length {n} outside 1..={MAX_OVERFLOW_RAW_BYTES}"
        )));
    }
    let raw_bytes = n as usize;

    if seen_b {
        let b = obj
            .get("b")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                AtlasFormatError::InvalidOverflowStub(
                    "overflow stub field 'b' must be a string".into(),
                )
            })?;
        let hash = validate_blake3_hex(b)?;
        Ok(OverflowStub::Single {
            blake3: hash,
            blake3_hex: b.to_string(),
            raw_bytes,
        })
    } else {
        let arr = obj
            .get("p")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                AtlasFormatError::InvalidOverflowStub(
                    "overflow stub field 'p' must be an array of strings".into(),
                )
            })?;
        if arr.is_empty() || arr.len() > MAX_OVERFLOW_PAGES {
            return Err(AtlasFormatError::InvalidOverflowStub(format!(
                "chunked overflow page count {} outside 1..={MAX_OVERFLOW_PAGES}",
                arr.len()
            )));
        }
        let mut pages = Vec::with_capacity(arr.len());
        for item in arr {
            let h = item.as_str().ok_or_else(|| {
                AtlasFormatError::InvalidOverflowStub(
                    "overflow stub page entry must be a string".into(),
                )
            })?;
            let hash = validate_blake3_hex(h)?;
            pages.push((hash, h.to_string()));
        }
        Ok(OverflowStub::Chunked { pages, raw_bytes })
    }
}

/// Serialize a validated `OverflowStub` into compact JSON bytes.
pub fn encode_overflow_stub(stub: &OverflowStub) -> Result<Vec<u8>, AtlasFormatError> {
    match stub {
        OverflowStub::Single {
            blake3_hex,
            raw_bytes,
            ..
        } => serde_json::to_vec(&SingleOverflowJson {
            b: blake3_hex,
            n: *raw_bytes,
        })
        .map_err(|e| AtlasFormatError::InvalidJson(e.to_string())),
        OverflowStub::Chunked { pages, raw_bytes } => serde_json::to_vec(&ChunkedOverflowJson {
            p: pages.iter().map(|(_, hex)| hex.as_str()).collect(),
            n: *raw_bytes,
        })
        .map_err(|e| AtlasFormatError::InvalidJson(e.to_string())),
    }
}

/// Fetch, cryptographically authenticate, bounded-decompress, and reassemble an
/// overflow record from content-addressed blobs.
pub fn reassemble_overflow<F, E>(stub: &OverflowStub, mut fetch_blob: F) -> Result<Vec<u8>, E>
where
    F: FnMut(&str) -> Result<Vec<u8>, E>,
    E: From<AtlasFormatError>,
{
    match stub {
        OverflowStub::Single {
            blake3,
            blake3_hex,
            raw_bytes,
        } => {
            let wire = fetch_blob(blake3_hex)?;
            let decoded =
                decode_verified_blob(&wire, blake3, Some(*raw_bytes), ObjectClass::OverflowSingle)?;
            Ok(decoded)
        }
        OverflowStub::Chunked { pages, raw_bytes } => {
            let mut running_sum = 0usize;
            let mut out = Vec::with_capacity(*raw_bytes);
            for (page_hash, page_hex) in pages {
                let wire = fetch_blob(page_hex)?;
                let page = decode_verified_blob(&wire, page_hash, None, ObjectClass::OverflowPage)?;
                running_sum = running_sum.checked_add(page.len()).ok_or_else(|| {
                    AtlasFormatError::InvalidOverflowStub("overflow running sum overflow".into())
                })?;
                if running_sum > MAX_OVERFLOW_RAW_BYTES {
                    return Err(AtlasFormatError::InvalidOverflowStub(format!(
                        "overflow running sum {running_sum} exceeds {MAX_OVERFLOW_RAW_BYTES}"
                    ))
                    .into());
                }
                out.extend_from_slice(&page);
            }
            if running_sum != *raw_bytes {
                return Err(AtlasFormatError::InvalidOverflowStub(format!(
                    "chunked overflow sum {running_sum} != declared n {raw_bytes}"
                ))
                .into());
            }
            Ok(out)
        }
    }
}

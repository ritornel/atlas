use std::io::{Read, Write};
use std::num::NonZeroU32;

use crate::AtlasFormatError;
use crate::caps::{
    DICT_WINDOW_LOG_MAX, MAX_DICT_RAW_BYTES, MAX_DICT_WIRE_BYTES, MAX_META_BLOB_RAW_BYTES,
    MAX_META_BLOB_WIRE_BYTES, MAX_OVERFLOW_PAGE_RAW_BYTES, MAX_OVERFLOW_PAGE_WIRE_BYTES,
    MAX_OVERFLOW_RAW_BYTES, MAX_OVERFLOW_SINGLE_WIRE_BYTES, MAX_SHARD_RAW_BYTES,
    MAX_SHARD_WIRE_BYTES, META_BLOB_WINDOW_LOG_MAX, OVERFLOW_PAGE_WINDOW_LOG_MAX,
    OVERFLOW_SINGLE_WINDOW_LOG_MAX, SHARD_WINDOW_LOG_MAX,
};
use crate::envelope::{FLAG_DICT, FLAG_ZSTD};

/// Standard zstd frame magic (`0xFD2FB528` little-endian).
const ZSTD_MAGIC_LE: [u8; 4] = 0xFD2F_B528u32.to_le_bytes();

/// Object class determining compressed, decompressed, and window-log bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectClass {
    Dict,
    Shard,
    OverflowSingle,
    OverflowPage,
    MetaBlob,
}

impl ObjectClass {
    pub const fn max_wire_bytes(self) -> usize {
        match self {
            Self::Dict => MAX_DICT_WIRE_BYTES,
            Self::Shard => MAX_SHARD_WIRE_BYTES,
            Self::OverflowSingle => MAX_OVERFLOW_SINGLE_WIRE_BYTES,
            Self::OverflowPage => MAX_OVERFLOW_PAGE_WIRE_BYTES,
            Self::MetaBlob => MAX_META_BLOB_WIRE_BYTES,
        }
    }

    pub const fn max_raw_bytes(self) -> usize {
        match self {
            Self::Dict => MAX_DICT_RAW_BYTES,
            Self::Shard => MAX_SHARD_RAW_BYTES,
            Self::OverflowSingle => MAX_OVERFLOW_RAW_BYTES,
            Self::OverflowPage => MAX_OVERFLOW_PAGE_RAW_BYTES,
            Self::MetaBlob => MAX_META_BLOB_RAW_BYTES,
        }
    }

    pub const fn window_log_max(self) -> u32 {
        match self {
            Self::Dict => DICT_WINDOW_LOG_MAX,
            Self::Shard => SHARD_WINDOW_LOG_MAX,
            Self::OverflowSingle => OVERFLOW_SINGLE_WINDOW_LOG_MAX,
            Self::OverflowPage => OVERFLOW_PAGE_WINDOW_LOG_MAX,
            Self::MetaBlob => META_BLOB_WINDOW_LOG_MAX,
        }
    }
}

/// Verified raw `<= 64 KiB` zstd dictionary with its embedded nonzero `dict_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZstdDict {
    bytes: Vec<u8>,
    dict_id: u32,
}

impl ZstdDict {
    /// Wrap already-authenticated dictionary bytes, checking size and `dict_id`.
    pub fn from_verified_bytes(
        bytes: Vec<u8>,
        expected_dict_id: u32,
    ) -> Result<Self, AtlasFormatError> {
        if bytes.is_empty() || bytes.len() > MAX_DICT_RAW_BYTES {
            return Err(AtlasFormatError::ZstdInvalidDict(format!(
                "dictionary length {} outside 1..={MAX_DICT_RAW_BYTES}",
                bytes.len()
            )));
        }
        if expected_dict_id == 0 {
            return Err(AtlasFormatError::ZstdInvalidDict(
                "expected_dict_id must be nonzero".into(),
            ));
        }
        let actual = zstd::zstd_safe::get_dict_id_from_dict(&bytes)
            .map(NonZeroU32::get)
            .unwrap_or(0);
        if actual == 0 || actual != expected_dict_id {
            return Err(AtlasFormatError::ZstdDictIdMismatch {
                expected: expected_dict_id,
                actual,
            });
        }
        Ok(Self {
            bytes,
            dict_id: actual,
        })
    }

    /// Raw uncompressed dictionary bytes.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Embedded nonzero zstd dictionary ID.
    pub const fn dict_id(&self) -> u32 {
        self.dict_id
    }
}

/// Decode a single zstd frame within the bounds of `docs/trust-and-envelope.md`, section 6.1:
/// - wire size `<= class.max_wire_bytes()`
/// - single complete frame (magic `0xFD2FB528`, `find_frame_compressed_size == len`)
/// - known content size matching `expected_raw_len` (or `1..=max_raw_bytes` when `None`)
/// - strict `dict_id` check (dictionary allowed only on `ObjectClass::Shard`)
/// - explicit `window_log_max(class.window_log_max())` before reading
/// - `.take(max_raw_bytes + 1)` and exact output length equality
pub fn decode_zstd_bounded(
    frame: &[u8],
    expected_raw_len: Option<usize>,
    class: ObjectClass,
    dict: Option<&ZstdDict>,
) -> Result<Vec<u8>, AtlasFormatError> {
    use zstd::zstd_safe::{
        find_frame_compressed_size, get_dict_id_from_frame, get_frame_content_size,
    };

    let max_wire = class.max_wire_bytes();
    if frame.len() > max_wire {
        return Err(AtlasFormatError::WireCapExceeded {
            actual: frame.len(),
            max: max_wire,
        });
    }

    if dict.is_some() && class != ObjectClass::Shard {
        return Err(AtlasFormatError::ZstdInvalidDict(
            "dictionaries are permitted only on normal shards".into(),
        ));
    }

    let max_raw = class.max_raw_bytes();
    if let Some(exp) = expected_raw_len
        && exp > max_raw
    {
        return Err(AtlasFormatError::ZstdBadContentSize {
            expected: Some(exp as u64),
            actual: None,
        });
    }

    if !frame.starts_with(&ZSTD_MAGIC_LE) || find_frame_compressed_size(frame) != Ok(frame.len()) {
        return Err(AtlasFormatError::ZstdNotSingleFrame);
    }

    let declared_size = match get_frame_content_size(frame) {
        Ok(Some(sz)) => sz,
        _ => {
            return Err(AtlasFormatError::ZstdBadContentSize {
                expected: expected_raw_len.map(|v| v as u64),
                actual: None,
            });
        }
    };

    if declared_size > max_raw as u64 {
        return Err(AtlasFormatError::ZstdBadContentSize {
            expected: expected_raw_len.map(|v| v as u64),
            actual: Some(declared_size),
        });
    }
    let target_len = match expected_raw_len {
        Some(exp) => {
            if declared_size != exp as u64 {
                return Err(AtlasFormatError::ZstdBadContentSize {
                    expected: Some(exp as u64),
                    actual: Some(declared_size),
                });
            }
            exp
        }
        None => {
            if declared_size == 0 {
                return Err(AtlasFormatError::ZstdBadContentSize {
                    expected: None,
                    actual: Some(0),
                });
            }
            declared_size as usize
        }
    };

    let actual_dict_id = get_dict_id_from_frame(frame)
        .map(NonZeroU32::get)
        .unwrap_or(0);
    let expected_dict_id = dict.map_or(0, ZstdDict::dict_id);
    if actual_dict_id != expected_dict_id {
        return Err(AtlasFormatError::ZstdDictIdMismatch {
            expected: expected_dict_id,
            actual: actual_dict_id,
        });
    }

    // RFC 8878 §3.1.1.1.2: when Single_Segment_Flag == 0, verify the declared
    // Window_Descriptor does not exceed the class window_log_max before entering libzstd.
    if let Some(&fhd) = frame.get(4)
        && (fhd & 0x20) == 0
    {
        let wd = *frame.get(5).ok_or(AtlasFormatError::ZstdNotSingleFrame)?;
        let exponent = u32::from(wd >> 3);
        let mantissa = u64::from(wd & 0x07);
        let window_log = 10 + exponent;
        let max_window = 1u64 << class.window_log_max();
        if window_log > 62 {
            return Err(AtlasFormatError::ZstdWindowExceeded);
        }
        let window_base = 1u64 << window_log;
        let window_size = window_base + (window_base / 8) * mantissa;
        if window_size > max_window {
            return Err(AtlasFormatError::ZstdWindowExceeded);
        }
    }

    let mut decoder = match dict {
        Some(d) => zstd::stream::read::Decoder::with_dictionary(frame, d.bytes())
            .map_err(|e| AtlasFormatError::ZstdDecodeFailed(e.to_string()))?,
        None => zstd::stream::read::Decoder::with_buffer(frame)
            .map_err(|e| AtlasFormatError::ZstdDecodeFailed(e.to_string()))?,
    };
    decoder
        .window_log_max(class.window_log_max())
        .map_err(|e| AtlasFormatError::ZstdDecodeFailed(e.to_string()))?;

    let mut out = Vec::with_capacity(target_len.min(MAX_SHARD_RAW_BYTES));
    decoder
        .take((max_raw + 1) as u64)
        .read_to_end(&mut out)
        .map_err(|e| {
            let msg = e.to_string();
            if msg.contains("too much memory") || msg.contains("window") {
                AtlasFormatError::ZstdWindowExceeded
            } else {
                AtlasFormatError::ZstdDecodeFailed(msg)
            }
        })?;

    if out.len() != target_len {
        return Err(AtlasFormatError::ZstdLengthMismatch {
            expected: target_len,
            actual: out.len(),
        });
    }
    Ok(out)
}

/// Authenticate a content-addressed `.zst` blob by BLAKE3 digest BEFORE decoding.
pub fn decode_verified_blob(
    wire: &[u8],
    expected_blake3: &[u8; 32],
    expected_raw_len: Option<usize>,
    class: ObjectClass,
) -> Result<Vec<u8>, AtlasFormatError> {
    let max_wire = class.max_wire_bytes();
    if wire.len() > max_wire {
        return Err(AtlasFormatError::WireCapExceeded {
            actual: wire.len(),
            max: max_wire,
        });
    }
    if blake3::hash(wire).as_bytes() != expected_blake3 {
        return Err(AtlasFormatError::BlobHashMismatch);
    }
    decode_zstd_bounded(wire, expected_raw_len, class, None)
}

/// Decode a Merkle-verified `RMA1` shard payload according to its header `flags`.
pub fn decode_shard_payload(
    payload: &[u8],
    flags: u8,
    uncompressed_len: usize,
    dict: Option<&ZstdDict>,
) -> Result<Vec<u8>, AtlasFormatError> {
    if (flags & FLAG_DICT) != 0 && (flags & FLAG_ZSTD) == 0 {
        return Err(AtlasFormatError::InvalidRma1Header(
            "dict flag set without zstd flag".into(),
        ));
    }
    if (flags & FLAG_ZSTD) != 0 {
        let uses_dict = (flags & FLAG_DICT) != 0;
        if uses_dict && dict.is_none() {
            return Err(AtlasFormatError::ZstdInvalidDict(
                "shard requires dictionary but none supplied".into(),
            ));
        }
        let effective_dict = if uses_dict { dict } else { None };
        decode_zstd_bounded(
            payload,
            Some(uncompressed_len),
            ObjectClass::Shard,
            effective_dict,
        )
    } else {
        if uncompressed_len > MAX_SHARD_RAW_BYTES {
            return Err(AtlasFormatError::ZstdBadContentSize {
                expected: Some(uncompressed_len as u64),
                actual: Some(payload.len() as u64),
            });
        }
        if payload.len() != uncompressed_len {
            return Err(AtlasFormatError::ZstdLengthMismatch {
                expected: uncompressed_len,
                actual: payload.len(),
            });
        }
        Ok(payload.to_vec())
    }
}

/// Compress a single zstd frame honoring class raw/wire/window bounds and
/// unconditionally writing the frame content size header.
pub fn compress_zstd_frame(
    raw: &[u8],
    level: i32,
    dict: Option<&ZstdDict>,
    class: ObjectClass,
) -> Result<Vec<u8>, AtlasFormatError> {
    let max_raw = class.max_raw_bytes();
    if raw.len() > max_raw {
        return Err(AtlasFormatError::ZstdBadContentSize {
            expected: Some(max_raw as u64),
            actual: Some(raw.len() as u64),
        });
    }
    if dict.is_some() && class != ObjectClass::Shard {
        return Err(AtlasFormatError::ZstdInvalidDict(
            "dictionaries are permitted only on normal shards".into(),
        ));
    }

    let mut encoder = match dict {
        Some(d) => zstd::stream::write::Encoder::with_dictionary(Vec::new(), level, d.bytes())
            .map_err(|e| AtlasFormatError::ZstdEncodeFailed(e.to_string()))?,
        None => zstd::stream::write::Encoder::new(Vec::new(), level)
            .map_err(|e| AtlasFormatError::ZstdEncodeFailed(e.to_string()))?,
    };
    encoder
        .window_log(class.window_log_max())
        .map_err(|e| AtlasFormatError::ZstdEncodeFailed(e.to_string()))?;
    encoder
        .set_pledged_src_size(Some(raw.len() as u64))
        .map_err(|e| AtlasFormatError::ZstdEncodeFailed(e.to_string()))?;
    encoder
        .include_contentsize(true)
        .map_err(|e| AtlasFormatError::ZstdEncodeFailed(e.to_string()))?;
    encoder
        .write_all(raw)
        .map_err(|e| AtlasFormatError::ZstdEncodeFailed(e.to_string()))?;
    let wire = encoder
        .finish()
        .map_err(|e| AtlasFormatError::ZstdEncodeFailed(e.to_string()))?;

    let max_wire = class.max_wire_bytes();
    if wire.len() > max_wire {
        return Err(AtlasFormatError::WireCapExceeded {
            actual: wire.len(),
            max: max_wire,
        });
    }
    Ok(wire)
}

/// Compress a normal shard payload with optional dictionary.
pub fn compress_shard(
    raw: &[u8],
    level: i32,
    dict: Option<&ZstdDict>,
) -> Result<Vec<u8>, AtlasFormatError> {
    compress_zstd_frame(raw, level, dict, ObjectClass::Shard)
}

/// Compress a bare content-addressed blob (dictionary, vocabulary, or overflow).
pub fn compress_blob(
    raw: &[u8],
    level: i32,
    class: ObjectClass,
) -> Result<Vec<u8>, AtlasFormatError> {
    compress_zstd_frame(raw, level, None, class)
}

/// Train a zstd dictionary (`<= 64 KiB`) from representative record/shard samples.
pub fn train_dict<S: AsRef<[u8]>>(
    samples: &[S],
    max_size: usize,
) -> Result<ZstdDict, AtlasFormatError> {
    if max_size == 0 || max_size > MAX_DICT_RAW_BYTES {
        return Err(AtlasFormatError::ZstdInvalidDict(format!(
            "dictionary max_size {max_size} outside 1..={MAX_DICT_RAW_BYTES}"
        )));
    }
    let bytes = zstd::dict::from_samples(samples, max_size)
        .map_err(|e| AtlasFormatError::ZstdInvalidDict(e.to_string()))?;
    let dict_id = zstd::zstd_safe::get_dict_id_from_dict(&bytes)
        .map(NonZeroU32::get)
        .ok_or_else(|| {
            AtlasFormatError::ZstdInvalidDict("trained dictionary has zero dict_id".into())
        })?;
    ZstdDict::from_verified_bytes(bytes, dict_id)
}

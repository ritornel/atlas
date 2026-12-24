use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::AtlasFormatError;
use crate::caps::{MAX_DUR_CELL_ENTRIES_EMIT, MAX_DUR_CELL_ENTRIES_PARSE};

/// Duration quantization bin width in deciseconds (`30.0 s`).
pub const DUR_BIN_WIDTH_DS: u16 = 300;
/// Saturated decisecond sentinel (`>= 6553.5 s`).
pub const DUR_SATURATED_DS: u16 = u16::MAX;
/// Fixed length of a binary `id/dur_ds` cell key (`tc: u16_le` + `b0..b3: [u16_le; 4]`).
pub const DUR_CELL_KEY_LEN: usize = 10;
/// Fixed length of a binary `id/dur_ds` cell header (`entry_count: u16_le`, `cell_flags: u8`).
pub const DUR_CELL_HEADER_LEN: usize = 3;
/// Fixed byte prefix of each `DurEntry` (`rg_uuid: 16`, `rel_uuid: 16`, `medium_pos: 2`).
pub const DUR_ENTRY_HEADER_LEN: usize = 34;
/// Cell flag bit 0: cell exceeded compiler emission cap and was truncated.
pub const DUR_FLAG_TRUNCATED: u8 = 0x01;
/// Default per-track match tolerance in deciseconds (`±2.0 s`).
pub const DEFAULT_TOL_DS: u16 = 20;
/// Maximum Stage 3a per-track tolerance (`DUR_BIN_WIDTH_DS / 2 = 150 ds`), guaranteeing
/// each of the 4 indexed tracks spans at most 2 adjacent bins (`<= 16` cells).
pub const MAX_STAGE3A_TOL_DS: u16 = DUR_BIN_WIDTH_DS / 2;
/// Hard Stage 3a cell probe cap (`2^4 = 16`).
pub const MAX_STAGE3A_PROBE_CELLS: usize = 16;
/// Stage 3b pitch-normalized probe expansion bounds (`±2.5%`).
pub const STAGE3B_PROBE_LO_MUL: f64 = 0.975;
pub const STAGE3B_PROBE_HI_MUL: f64 = 1.025;
/// Stage 3b total-duration ratio guard (`0.970..=1.030`).
pub const STAGE3B_MIN_RATIO: f64 = 0.970;
pub const STAGE3B_MAX_RATIO: f64 = 1.030;

/// Half-up decisecond quantization clamped to `65535`:
/// `d_ds = ((duration_ms + 50) / 100).min(65535) as u16`.
pub fn ms_to_ds(duration_ms: u64) -> u16 {
    let rounded = duration_ms.saturating_add(50) / 100;
    rounded.min(u64::from(DUR_SATURATED_DS)) as u16
}

/// Map a decisecond duration to its 30.0-second cell bin index.
pub const fn ds_to_bin(d_ds: u16) -> u16 {
    d_ds / DUR_BIN_WIDTH_DS
}

/// 10-byte `id/dur_ds` cell key (`tc: u16_le`, `b0..b3: [u16_le; 4]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DurCellKey {
    pub tc: u16,
    pub bins: [u16; 4],
}

impl DurCellKey {
    /// Construct a cell key from a track duration slice (`3..=65535` tracks).
    ///
    /// For `tc == 3`, `bins[3]` is strictly `0` (candidate-only indexing).
    pub fn from_durs_ds(durs_ds: &[u16]) -> Result<Self, AtlasFormatError> {
        if durs_ds.len() < 3 || durs_ds.len() > usize::from(u16::MAX) {
            return Err(AtlasFormatError::InvalidDurCell(format!(
                "track count {} outside 3..=65535",
                durs_ds.len()
            )));
        }
        let b3 = if durs_ds.len() >= 4 {
            ds_to_bin(durs_ds[3])
        } else {
            0
        };
        Ok(Self {
            tc: durs_ds.len() as u16,
            bins: [
                ds_to_bin(durs_ds[0]),
                ds_to_bin(durs_ds[1]),
                ds_to_bin(durs_ds[2]),
                b3,
            ],
        })
    }

    /// Encode to exact 10-byte little-endian wire format.
    pub fn to_bytes(self) -> [u8; DUR_CELL_KEY_LEN] {
        let mut out = [0u8; DUR_CELL_KEY_LEN];
        out[0..2].copy_from_slice(&self.tc.to_le_bytes());
        out[2..4].copy_from_slice(&self.bins[0].to_le_bytes());
        out[4..6].copy_from_slice(&self.bins[1].to_le_bytes());
        out[6..8].copy_from_slice(&self.bins[2].to_le_bytes());
        out[8..10].copy_from_slice(&self.bins[3].to_le_bytes());
        out
    }

    /// Decode from exact 10-byte little-endian wire format.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, AtlasFormatError> {
        if bytes.len() != DUR_CELL_KEY_LEN {
            return Err(AtlasFormatError::InvalidDurCell(format!(
                "cell key len {} != {DUR_CELL_KEY_LEN}",
                bytes.len()
            )));
        }
        let tc = u16::from_le_bytes([bytes[0], bytes[1]]);
        if tc < 3 {
            return Err(AtlasFormatError::InvalidDurCell(format!(
                "cell key track count {tc} < 3"
            )));
        }
        let bins = [
            u16::from_le_bytes([bytes[2], bytes[3]]),
            u16::from_le_bytes([bytes[4], bytes[5]]),
            u16::from_le_bytes([bytes[6], bytes[7]]),
            u16::from_le_bytes([bytes[8], bytes[9]]),
        ];
        if tc == 3 && bins[3] != 0 {
            return Err(AtlasFormatError::InvalidDurCell(format!(
                "tc == 3 cell key must have b3 == 0, got {}",
                bins[3]
            )));
        }
        Ok(Self { tc, bins })
    }
}

/// One medium entry inside an `id/dur_ds` binary cell.
///
/// Field declaration order matches the frozen lexicographic sort and dedup order:
/// `(rg_uuid, rel_uuid, medium_pos, durs_ds)`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct DurEntry {
    pub rg_uuid: [u8; 16],
    pub rel_uuid: [u8; 16],
    pub medium_pos: u16,
    pub durs_ds: Vec<u16>,
}

impl DurEntry {
    /// Format `rg_uuid` as a canonical lowercase hyphenated RFC 4122 UUID.
    pub fn rg_uuid_string(&self) -> String {
        format_uuid_bytes(&self.rg_uuid)
    }

    /// Format `rel_uuid` as a canonical lowercase hyphenated RFC 4122 UUID.
    pub fn rel_uuid_string(&self) -> String {
        format_uuid_bytes(&self.rel_uuid)
    }
}

/// Format 16 RFC 4122 big-endian bytes as `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`.
pub fn format_uuid_bytes(b: &[u8; 16]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-\
         {:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

/// Parse a canonical hyphenated RFC 4122 UUID string into 16 big-endian bytes.
pub fn parse_uuid_bytes(s: &str) -> Result<[u8; 16], AtlasFormatError> {
    let bytes = s.as_bytes();
    if bytes.len() != 36
        || bytes[8] != b'-'
        || bytes[13] != b'-'
        || bytes[18] != b'-'
        || bytes[23] != b'-'
    {
        return Err(AtlasFormatError::InvalidHex(format!("invalid UUID: {s}")));
    }
    let hex_only: String = s.chars().filter(|&c| c != '-').collect();
    if !hex_only
        .bytes()
        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        return Err(AtlasFormatError::InvalidHex(format!(
            "UUID must be lowercase hex: {s}"
        )));
    }
    let raw = hex::decode(&hex_only).map_err(|e| AtlasFormatError::InvalidHex(e.to_string()))?;
    raw.try_into()
        .map_err(|_| AtlasFormatError::InvalidHex("UUID byte length != 16".into()))
}

/// Decoded `id/dur_ds` binary cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DurCell {
    pub tc: u16,
    pub truncated: bool,
    pub entries: Vec<DurEntry>,
}

/// Encode `entries` for a cell of track count `tc`, deterministically sorting,
/// deduplicating, and capping at `MAX_DUR_CELL_ENTRIES_EMIT` (setting bit 0 of
/// `cell_flags` if truncated). Returns `(body_bytes, was_truncated)`.
pub fn encode_dur_cell(
    tc: u16,
    mut entries: Vec<DurEntry>,
) -> Result<(Vec<u8>, bool), AtlasFormatError> {
    if tc < 3 {
        return Err(AtlasFormatError::InvalidDurCell(format!(
            "track count {tc} < 3"
        )));
    }
    if entries.is_empty() {
        return Err(AtlasFormatError::InvalidDurCell(
            "cell must contain at least one entry".into(),
        ));
    }
    let tc_usize = usize::from(tc);
    for e in &entries {
        if e.medium_pos == 0 {
            return Err(AtlasFormatError::InvalidDurCell(
                "entry medium_pos must be >= 1".into(),
            ));
        }
        if e.durs_ds.len() != tc_usize {
            return Err(AtlasFormatError::InvalidDurCell(format!(
                "entry duration count {} != tc {tc}",
                e.durs_ds.len()
            )));
        }
    }

    entries.sort();
    entries.dedup();

    let truncated = entries.len() > MAX_DUR_CELL_ENTRIES_EMIT;
    if truncated {
        entries.truncate(MAX_DUR_CELL_ENTRIES_EMIT);
    }

    let entry_len = DUR_ENTRY_HEADER_LEN
        .checked_add(
            tc_usize
                .checked_mul(2)
                .ok_or_else(|| AtlasFormatError::InvalidDurCell("entry size overflow".into()))?,
        )
        .ok_or_else(|| AtlasFormatError::InvalidDurCell("entry size overflow".into()))?;
    let total_len = DUR_CELL_HEADER_LEN
        .checked_add(
            entries
                .len()
                .checked_mul(entry_len)
                .ok_or_else(|| AtlasFormatError::InvalidDurCell("cell size overflow".into()))?,
        )
        .ok_or_else(|| AtlasFormatError::InvalidDurCell("cell size overflow".into()))?;

    let entry_count = u16::try_from(entries.len())
        .map_err(|_| AtlasFormatError::InvalidDurCell("entry_count overflows u16".into()))?;
    let flags = if truncated { DUR_FLAG_TRUNCATED } else { 0 };

    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(&entry_count.to_le_bytes());
    out.push(flags);
    for e in &entries {
        out.extend_from_slice(&e.rg_uuid);
        out.extend_from_slice(&e.rel_uuid);
        out.extend_from_slice(&e.medium_pos.to_le_bytes());
        for &d in &e.durs_ds {
            out.extend_from_slice(&d.to_le_bytes());
        }
    }
    Ok((out, truncated))
}

/// Decode and strictly validate a binary `id/dur_ds` cell body against `key`.
pub fn decode_dur_cell(key: &DurCellKey, body: &[u8]) -> Result<DurCell, AtlasFormatError> {
    if key.tc < 3 {
        return Err(AtlasFormatError::InvalidDurCell(format!(
            "track count {} < 3",
            key.tc
        )));
    }
    if key.tc == 3 && key.bins[3] != 0 {
        return Err(AtlasFormatError::InvalidDurCell(format!(
            "tc == 3 cell key must have b3 == 0, got {}",
            key.bins[3]
        )));
    }
    if body.len() < DUR_CELL_HEADER_LEN {
        return Err(AtlasFormatError::InvalidDurCell(
            "cell body shorter than 3-byte header".into(),
        ));
    }
    let entry_count = u16::from_le_bytes([body[0], body[1]]) as usize;
    let cell_flags = body[2];

    if entry_count == 0 || entry_count > MAX_DUR_CELL_ENTRIES_PARSE {
        return Err(AtlasFormatError::InvalidDurCell(format!(
            "entry_count {entry_count} outside 1..={MAX_DUR_CELL_ENTRIES_PARSE}"
        )));
    }
    if (cell_flags & !DUR_FLAG_TRUNCATED) != 0 {
        return Err(AtlasFormatError::InvalidDurCell(format!(
            "reserved cell_flags bits set: 0x{cell_flags:02x}"
        )));
    }

    let tc_usize = usize::from(key.tc);
    let entry_len = tc_usize
        .checked_mul(2)
        .and_then(|n| DUR_ENTRY_HEADER_LEN.checked_add(n))
        .ok_or_else(|| AtlasFormatError::InvalidDurCell("entry_len overflow".into()))?;
    let expected_len = entry_count
        .checked_mul(entry_len)
        .and_then(|n| DUR_CELL_HEADER_LEN.checked_add(n))
        .ok_or_else(|| AtlasFormatError::InvalidDurCell("body_len overflow".into()))?;
    if body.len() != expected_len {
        return Err(AtlasFormatError::InvalidDurCell(format!(
            "cell body len {} != expected {expected_len}",
            body.len()
        )));
    }

    let mut entries = Vec::with_capacity(entry_count);
    let mut pos = DUR_CELL_HEADER_LEN;
    for _ in 0..entry_count {
        let rg_uuid: [u8; 16] = body[pos..pos + 16]
            .try_into()
            .map_err(|_| AtlasFormatError::InvalidDurCell("bad rg_uuid slice".into()))?;
        let rel_uuid: [u8; 16] = body[pos + 16..pos + 32]
            .try_into()
            .map_err(|_| AtlasFormatError::InvalidDurCell("bad rel_uuid slice".into()))?;
        let medium_pos = u16::from_le_bytes([body[pos + 32], body[pos + 33]]);
        if medium_pos == 0 {
            return Err(AtlasFormatError::InvalidDurCell(
                "entry medium_pos must be >= 1".into(),
            ));
        }
        let mut durs_ds = Vec::with_capacity(tc_usize);
        let durs_base = pos + DUR_ENTRY_HEADER_LEN;
        for t in 0..tc_usize {
            let off = durs_base + t * 2;
            durs_ds.push(u16::from_le_bytes([body[off], body[off + 1]]));
        }
        let entry_key = DurCellKey::from_durs_ds(&durs_ds)?;
        if entry_key != *key {
            return Err(AtlasFormatError::InvalidDurCell(format!(
                "entry bins {:?} (tc={}) do not match cell key {:?} (tc={})",
                entry_key.bins, entry_key.tc, key.bins, key.tc
            )));
        }
        let entry = DurEntry {
            rg_uuid,
            rel_uuid,
            medium_pos,
            durs_ds,
        };
        if let Some(prev) = entries.last()
            && &entry <= prev
        {
            return Err(AtlasFormatError::InvalidDurCell(
                "cell entries must be strictly ascending without duplicates".into(),
            ));
        }
        entries.push(entry);
        pos += entry_len;
    }

    Ok(DurCell {
        tc: key.tc,
        truncated: (cell_flags & DUR_FLAG_TRUNCATED) != 0,
        entries,
    })
}

/// Generate the sorted, deduplicated Stage 3a neighboring-bin Cartesian probe
/// cells for `q_ds` with per-track tolerance `tol_ds`.
pub fn probe_cells_stage3a(q_ds: &[u16], tol_ds: u16) -> Result<Vec<DurCellKey>, AtlasFormatError> {
    if q_ds.len() < 3 || q_ds.len() > usize::from(u16::MAX) {
        return Err(AtlasFormatError::InvalidDurCell(format!(
            "track count {} outside 3..=65535",
            q_ds.len()
        )));
    }
    if tol_ds > MAX_STAGE3A_TOL_DS {
        return Err(AtlasFormatError::InvalidDurCell(format!(
            "Stage 3a tol_ds {tol_ds} exceeds maximum {MAX_STAGE3A_TOL_DS}"
        )));
    }
    let tc = q_ds.len() as u16;
    let indexed = q_ds.len().min(4);
    let mut ranges = [(0u16, 0u16); 4];
    for i in 0..indexed {
        let lo = ds_to_bin(q_ds[i].saturating_sub(tol_ds));
        let hi = ds_to_bin(q_ds[i].saturating_add(tol_ds));
        ranges[i] = (lo, hi);
    }
    let cells = cartesian_cells(tc, ranges);
    if cells.len() > MAX_STAGE3A_PROBE_CELLS {
        return Err(AtlasFormatError::InvalidDurCell(format!(
            "Stage 3a probe generated {} cells, exceeding {MAX_STAGE3A_PROBE_CELLS}",
            cells.len()
        )));
    }
    Ok(cells)
}

/// Generate the sorted, deduplicated Stage 3b pitch-normalized (`±2.5%`)
/// Cartesian probe cells for `q_ds`.
pub fn probe_cells_stage3b(q_ds: &[u16]) -> Result<Vec<DurCellKey>, AtlasFormatError> {
    if q_ds.len() < 3 || q_ds.len() > usize::from(u16::MAX) {
        return Err(AtlasFormatError::InvalidDurCell(format!(
            "track count {} outside 3..=65535",
            q_ds.len()
        )));
    }
    let tc = q_ds.len() as u16;
    let indexed = q_ds.len().min(4);
    let mut ranges = [(0u16, 0u16); 4];
    for i in 0..indexed {
        let lo_ds = (f64::from(q_ds[i]) * STAGE3B_PROBE_LO_MUL)
            .floor()
            .clamp(0.0, f64::from(DUR_SATURATED_DS)) as u16;
        let hi_ds = (f64::from(q_ds[i]) * STAGE3B_PROBE_HI_MUL)
            .ceil()
            .clamp(0.0, f64::from(DUR_SATURATED_DS)) as u16;
        ranges[i] = (ds_to_bin(lo_ds), ds_to_bin(hi_ds));
    }
    Ok(cartesian_cells(tc, ranges))
}

fn cartesian_cells(tc: u16, ranges: [(u16, u16); 4]) -> Vec<DurCellKey> {
    let mut out = BTreeSet::new();
    for b0 in ranges[0].0..=ranges[0].1 {
        for b1 in ranges[1].0..=ranges[1].1 {
            for b2 in ranges[2].0..=ranges[2].1 {
                for b3 in ranges[3].0..=ranges[3].1 {
                    out.insert(DurCellKey {
                        tc,
                        bins: [b0, b1, b2, b3],
                    });
                }
            }
        }
    }
    out.into_iter().collect()
}

/// Match quality and saturation safety metadata for a candidate `DurEntry`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DurMatchScore {
    pub max_diff_ds: u16,
    pub sum_diff_ds: u32,
    pub saturated_tracks: usize,
    pub non_saturated_tracks: usize,
    pub pitch_ratio: Option<f64>,
}

impl DurMatchScore {
    /// Total matched track count (`saturated_tracks + non_saturated_tracks`).
    pub const fn total_tracks(&self) -> usize {
        self.saturated_tracks + self.non_saturated_tracks
    }

    /// Returns `true` when enough non-saturated tracks confirm the duration match
    /// to permit automatic attachment (subject to truncation and tag checks).
    ///
    /// Three-track media (`tc == 3`) are strictly candidate-only and never
    /// auto-attach on duration alone. Tracks saturated at `65535` (`>= 6553.5 s`)
    /// never establish an automatic attachment on their own.
    pub const fn can_auto_attach(&self) -> bool {
        if self.total_tracks() < 4 {
            return false;
        }
        if self.saturated_tracks == 0 {
            self.non_saturated_tracks >= 4
        } else {
            self.non_saturated_tracks >= 2
        }
    }
}

/// Check whether `entry` matches query `q_ds` within `±tol_ds` (Stage 3a).
pub fn match_entry_stage3a(q_ds: &[u16], entry: &DurEntry, tol_ds: u16) -> Option<DurMatchScore> {
    if q_ds.len() < 3 || q_ds.len() != entry.durs_ds.len() {
        return None;
    }
    let tol = i32::from(tol_ds);
    let mut max_diff = 0u16;
    let mut sum_diff = 0u32;
    let mut saturated = 0usize;
    let mut non_saturated = 0usize;

    for (&q, &d) in q_ds.iter().zip(entry.durs_ds.iter()) {
        let diff = (i32::from(d) - i32::from(q)).abs();
        if diff > tol {
            return None;
        }
        let diff_u16 = diff as u16;
        if diff_u16 > max_diff {
            max_diff = diff_u16;
        }
        sum_diff = sum_diff.saturating_add(u32::from(diff_u16));
        if q == DUR_SATURATED_DS || d == DUR_SATURATED_DS {
            saturated += 1;
        } else {
            non_saturated += 1;
        }
    }

    Some(DurMatchScore {
        max_diff_ds: max_diff,
        sum_diff_ds: sum_diff,
        saturated_tracks: saturated,
        non_saturated_tracks: non_saturated,
        pitch_ratio: None,
    })
}

/// Check whether `entry` matches query `q_ds` under Stage 3b total-duration
/// pitch normalization (`0.970 <= ratio <= 1.030`, per-track `±tol_ds`).
pub fn match_entry_stage3b(q_ds: &[u16], entry: &DurEntry, tol_ds: u16) -> Option<DurMatchScore> {
    if q_ds.len() < 3 || q_ds.len() != entry.durs_ds.len() {
        return None;
    }
    let sum_q: u64 = q_ds.iter().map(|&v| u64::from(v)).sum();
    let sum_d: u64 = entry.durs_ds.iter().map(|&v| u64::from(v)).sum();
    if sum_q == 0 || sum_d == 0 {
        return None;
    }
    let ratio = (sum_d as f64) / (sum_q as f64);
    if !(STAGE3B_MIN_RATIO..=STAGE3B_MAX_RATIO).contains(&ratio) {
        return None;
    }

    let tol = i32::from(tol_ds);
    let mut max_diff = 0u16;
    let mut sum_diff = 0u32;
    let mut saturated = 0usize;
    let mut non_saturated = 0usize;

    for (&q, &d) in q_ds.iter().zip(entry.durs_ds.iter()) {
        let q_norm = (f64::from(q) * ratio)
            .round()
            .clamp(0.0, f64::from(DUR_SATURATED_DS)) as i32;
        let diff = (i32::from(d) - q_norm).abs();
        if diff > tol {
            return None;
        }
        let diff_u16 = diff as u16;
        if diff_u16 > max_diff {
            max_diff = diff_u16;
        }
        sum_diff = sum_diff.saturating_add(u32::from(diff_u16));
        if q == DUR_SATURATED_DS || d == DUR_SATURATED_DS {
            saturated += 1;
        } else {
            non_saturated += 1;
        }
    }

    Some(DurMatchScore {
        max_diff_ds: max_diff,
        sum_diff_ds: sum_diff,
        saturated_tracks: saturated,
        non_saturated_tracks: non_saturated,
        pitch_ratio: Some(ratio),
    })
}

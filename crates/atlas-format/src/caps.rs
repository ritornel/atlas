use serde::{Deserialize, Serialize};

use crate::AtlasFormatError;

/// Highest manifest/pointer schema version supported by this v1 implementation.
pub const CLIENT_MAX_SCHEMA: u32 = 1;

/// Pinned Unicode version label declared in `manifest.json`.
pub const ATLAS_UNICODE_VERSION: &str = "16.0.0";

// --- Per-class wire, decompressed, and zstd window bounds ---

pub const MAX_CONTROL_BYTES: usize = 64 * 1024;
pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;

pub const MAX_DICT_WIRE_BYTES: usize = 64 * 1024;
pub const MAX_DICT_RAW_BYTES: usize = 64 * 1024;
pub const DICT_WINDOW_LOG_MAX: u32 = 16;

pub const MAX_SHARD_WIRE_BYTES: usize = 256 * 1024;
pub const MAX_SHARD_RAW_BYTES: usize = 1024 * 1024;
pub const SHARD_WINDOW_LOG_MAX: u32 = 20;

pub const MAX_OVERFLOW_SINGLE_WIRE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_OVERFLOW_RAW_BYTES: usize = 16 * 1024 * 1024;
pub const OVERFLOW_SINGLE_WINDOW_LOG_MAX: u32 = 24;

pub const MAX_OVERFLOW_PAGE_WIRE_BYTES: usize = 1024 * 1024;
pub const MAX_OVERFLOW_PAGE_RAW_BYTES: usize = 1024 * 1024;
pub const OVERFLOW_PAGE_WINDOW_LOG_MAX: u32 = 20;
pub const MAX_OVERFLOW_PAGES: usize = 16;

/// Decimal byte threshold above which a JSON record moves to overflow blobs.
pub const OVERFLOW_RECORD_THRESHOLD_BYTES: usize = 48_000;

pub const MAX_META_BLOB_WIRE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_META_BLOB_RAW_BYTES: usize = 16 * 1024 * 1024;
pub const META_BLOB_WINDOW_LOG_MAX: u32 = 24;

// --- Envelope, trust, and framing bounds ---

pub const MAX_RECORDS_PER_SHARD: usize = 16_384;
pub const MAX_MERKLE_DEPTH: u8 = 20;
pub const MAX_SHARDS_PER_NAMESPACE: u32 = 1 << 20;
pub const MAX_JSON_DEPTH: usize = 32;
pub const MAX_ROOT_SIGNATURES: usize = 32;
pub const MAX_LATEST_SIGNATURES: usize = 16;
pub const MAX_ROOT_KEYS: usize = 16;
pub const MAX_ROOT_CHAIN_STEPS: u32 = 32;
pub const MAX_LATEST_SPAN_SECS: i64 = 45 * 86_400;
pub const MAX_CLOCK_FUTURE_SKEW_SECS: i64 = 86_400;

// --- Hard parser safety ceilings (enforced on untrusted input) ---

pub const MAX_KEY_BYTES_PARSE: usize = 2_048;
pub const MAX_TITLE_CANDIDATES_PARSE: usize = 16_384;
pub const MAX_CREDITS_PARSE: usize = 32_768;
pub const MAX_TRACKS_PARSE: usize = 16_384;
pub const MAX_DUR_CELL_ENTRIES_PARSE: usize = 16_384;
pub const MAX_URLS_PARSE: usize = 128;
pub const MAX_STRING_BYTES_PARSE: usize = 65_536;
pub const MAX_URL_BYTES_PARSE: usize = 2_048;

// --- Compiler logical emission caps (intentional truncation boundaries) ---

pub const MAX_KEY_BYTES_EMIT: usize = 1_024;
pub const MAX_TITLE_ARTIST_BYTES_EMIT: usize = 512;
pub const MAX_TITLE_NAME_BYTES_EMIT: usize = 511;
pub const MAX_TITLE_CANDIDATES_EMIT: usize = 8_192;
pub const MAX_CREDITS_EMIT: usize = 16_384;
pub const MAX_TRACKS_EMIT: usize = 8_192;
pub const MAX_DUR_CELL_ENTRIES_EMIT: usize = 8_192;
pub const MAX_URLS_EMIT: usize = 64;

/// Publish-time census metrics across 100% of emitted Atlas records.
///
/// Untruncated structural maxima must stay at or below 50% of their hard parser
/// safety ceilings (`>= 2x` headroom), and normal shards must keep safe margin
/// below the 256 KiB wire / 1 MiB decompressed ceilings.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorpusCensus {
    pub max_key_bytes_untruncated: usize,
    pub max_title_candidates_untruncated: usize,
    pub max_credits_untruncated: usize,
    #[serde(default)]
    pub max_role_strings: usize,
    #[serde(default)]
    pub max_name_variations_untruncated: usize,
    pub max_tracks_untruncated: usize,
    pub max_dur_cell_entries_untruncated: usize,
    pub max_urls_untruncated: usize,
    pub max_string_bytes_untruncated: usize,
    pub max_url_bytes_untruncated: usize,
    pub max_records_per_shard: usize,
    pub max_shard_wire_bytes: usize,
    pub max_shard_raw_bytes: usize,
    pub max_overflow_raw_bytes: usize,
    pub max_overflow_pages: usize,
    pub truncated_title_keys: u64,
    pub truncated_credit_lists: u64,
    #[serde(default)]
    pub truncated_name_variations: u64,
    pub truncated_track_lists: u64,
    pub truncated_dur_cells: u64,
    pub truncated_url_lists: u64,
    pub dropped_overlong_keys: u64,
    pub overflow_records_single: u64,
    pub overflow_records_chunked: u64,
}

impl CorpusCensus {
    /// Merge another shard/partition census into `self`.
    pub fn merge(&mut self, other: &Self) {
        self.max_key_bytes_untruncated = self
            .max_key_bytes_untruncated
            .max(other.max_key_bytes_untruncated);
        self.max_title_candidates_untruncated = self
            .max_title_candidates_untruncated
            .max(other.max_title_candidates_untruncated);
        self.max_credits_untruncated = self
            .max_credits_untruncated
            .max(other.max_credits_untruncated);
        self.max_role_strings = self.max_role_strings.max(other.max_role_strings);
        self.max_name_variations_untruncated = self
            .max_name_variations_untruncated
            .max(other.max_name_variations_untruncated);
        self.max_tracks_untruncated = self
            .max_tracks_untruncated
            .max(other.max_tracks_untruncated);
        self.max_dur_cell_entries_untruncated = self
            .max_dur_cell_entries_untruncated
            .max(other.max_dur_cell_entries_untruncated);
        self.max_urls_untruncated = self.max_urls_untruncated.max(other.max_urls_untruncated);
        self.max_string_bytes_untruncated = self
            .max_string_bytes_untruncated
            .max(other.max_string_bytes_untruncated);
        self.max_url_bytes_untruncated = self
            .max_url_bytes_untruncated
            .max(other.max_url_bytes_untruncated);
        self.max_records_per_shard = self.max_records_per_shard.max(other.max_records_per_shard);
        self.max_shard_wire_bytes = self.max_shard_wire_bytes.max(other.max_shard_wire_bytes);
        self.max_shard_raw_bytes = self.max_shard_raw_bytes.max(other.max_shard_raw_bytes);
        self.max_overflow_raw_bytes = self
            .max_overflow_raw_bytes
            .max(other.max_overflow_raw_bytes);
        self.max_overflow_pages = self.max_overflow_pages.max(other.max_overflow_pages);

        self.truncated_title_keys = self
            .truncated_title_keys
            .saturating_add(other.truncated_title_keys);
        self.truncated_credit_lists = self
            .truncated_credit_lists
            .saturating_add(other.truncated_credit_lists);
        self.truncated_name_variations = self
            .truncated_name_variations
            .saturating_add(other.truncated_name_variations);
        self.truncated_track_lists = self
            .truncated_track_lists
            .saturating_add(other.truncated_track_lists);
        self.truncated_dur_cells = self
            .truncated_dur_cells
            .saturating_add(other.truncated_dur_cells);
        self.truncated_url_lists = self
            .truncated_url_lists
            .saturating_add(other.truncated_url_lists);
        self.dropped_overlong_keys = self
            .dropped_overlong_keys
            .saturating_add(other.dropped_overlong_keys);
        self.overflow_records_single = self
            .overflow_records_single
            .saturating_add(other.overflow_records_single);
        self.overflow_records_chunked = self
            .overflow_records_chunked
            .saturating_add(other.overflow_records_chunked);
    }

    /// Enforce the mandatory publish-time `>= 2x` headroom census gate.
    pub fn check_headroom_gate(&self) -> Result<(), AtlasFormatError> {
        let mut violations = Vec::new();
        let mut check_2x = |name: &str, measured: usize, limit: usize| {
            if measured.saturating_mul(2) > limit {
                violations.push(format!(
                    "{name}: measured {measured} exceeds 50% of parser limit {limit}"
                ));
            }
        };

        check_2x(
            "max_key_bytes_untruncated",
            self.max_key_bytes_untruncated,
            MAX_KEY_BYTES_PARSE,
        );
        check_2x(
            "max_title_candidates_untruncated",
            self.max_title_candidates_untruncated,
            MAX_TITLE_CANDIDATES_PARSE,
        );
        check_2x(
            "max_credits_untruncated",
            self.max_credits_untruncated,
            MAX_CREDITS_PARSE,
        );
        check_2x("max_role_strings", self.max_role_strings, MAX_CREDITS_PARSE);
        check_2x(
            "max_name_variations_untruncated",
            self.max_name_variations_untruncated,
            MAX_CREDITS_PARSE,
        );
        check_2x(
            "max_tracks_untruncated",
            self.max_tracks_untruncated,
            MAX_TRACKS_PARSE,
        );
        check_2x(
            "max_dur_cell_entries_untruncated",
            self.max_dur_cell_entries_untruncated,
            MAX_DUR_CELL_ENTRIES_PARSE,
        );
        check_2x(
            "max_urls_untruncated",
            self.max_urls_untruncated,
            MAX_URLS_PARSE,
        );
        check_2x(
            "max_string_bytes_untruncated",
            self.max_string_bytes_untruncated,
            MAX_STRING_BYTES_PARSE,
        );
        check_2x(
            "max_url_bytes_untruncated",
            self.max_url_bytes_untruncated,
            MAX_URL_BYTES_PARSE,
        );
        check_2x(
            "max_records_per_shard",
            self.max_records_per_shard,
            MAX_RECORDS_PER_SHARD,
        );

        let shard_wire_gate = MAX_SHARD_WIRE_BYTES * 80 / 100;
        if self.max_shard_wire_bytes > shard_wire_gate {
            violations.push(format!(
                "max_shard_wire_bytes: {} exceeds 80% gate {} (cap {})",
                self.max_shard_wire_bytes, shard_wire_gate, MAX_SHARD_WIRE_BYTES
            ));
        }
        let shard_raw_gate = MAX_SHARD_RAW_BYTES * 80 / 100;
        if self.max_shard_raw_bytes > shard_raw_gate {
            violations.push(format!(
                "max_shard_raw_bytes: {} exceeds 80% gate {} (cap {})",
                self.max_shard_raw_bytes, shard_raw_gate, MAX_SHARD_RAW_BYTES
            ));
        }
        if self.max_overflow_raw_bytes > MAX_OVERFLOW_RAW_BYTES {
            violations.push(format!(
                "max_overflow_raw_bytes: {} exceeds hard cap {}",
                self.max_overflow_raw_bytes, MAX_OVERFLOW_RAW_BYTES
            ));
        }
        if self.max_overflow_pages > MAX_OVERFLOW_PAGES {
            violations.push(format!(
                "max_overflow_pages: {} exceeds hard cap {}",
                self.max_overflow_pages, MAX_OVERFLOW_PAGES
            ));
        }

        if violations.is_empty() {
            Ok(())
        } else {
            Err(AtlasFormatError::CensusGateFailed(violations))
        }
    }
}

use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use atlas_credits::roles::{classify_discogs_role, split_discogs_role_text};
use atlas_format::normalize::is_allowlisted_outbound_url;
use flate2::read::MultiGzDecoder;
use sha2::{Digest, Sha256};

use crate::error::CompilerError;

/// Maximum emitted outbound URL length (`MAX_URL_BYTES_PARSE / 2` for 2x headroom).
pub const MAX_URL_BYTES_EMIT: usize = 1_024;

/// The year each of MusicBrainz's albums first came out, as `rg_id` and `year`: the earliest
/// date of its releases, without the cancelled ones (status 6). MusicBrainz works it out the
/// same way, but does not publish the result under CC0.
pub const MB_FIRST_YEARS: &str = "SELECT r.release_group AS rg_id, min(e.date_year) AS year \
     FROM (SELECT release, date_year FROM mb.release_country \
           UNION ALL \
           SELECT release, date_year FROM mb.release_unknown_country) e \
     JOIN mb.release r ON r.id = e.release \
     WHERE r.status IS DISTINCT FROM 6 \
     GROUP BY r.release_group";

/// Returns `true` if `role_text` contains at least one role piece that
/// classifies into a role class (`atlas_credits::roles`).
pub fn role_text_has_classed_credit(role_text: &str) -> bool {
    split_discogs_role_text(role_text)
        .into_iter()
        .any(|(role, detail)| classify_discogs_role(role, detail).is_some())
}

/// Canonical standalone Discogs release eligibility predicate (`master_id IS NULL`,
/// unlinked to MusicBrainz): eligible iff `track_count >= 4 || has_classed_credit`.
#[inline]
pub const fn is_eligible_standalone_release(track_count: u32, has_classed_credit: bool) -> bool {
    track_count >= 4 || has_classed_credit
}

/// Outcome of classifying a candidate MusicBrainz outbound URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlClassification {
    /// Matched a high-value category, passed the outbound allowlist, and fits `<= 1,024 B`.
    Accepted(&'static str),
    /// Did not match any high-value outbound URL category.
    Unmatched,
    /// Matched a high-value category, but failed `is_allowlisted_outbound_url`.
    Disallowed,
    /// Matched a high-value category and passed the allowlist, but exceeded `MAX_URL_BYTES_EMIT`.
    Overlong,
}

/// Counts of candidate high-value URLs explicitly filtered before emission.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct UrlFilterCounts {
    pub filtered_overlong_urls: u64,
    pub filtered_disallowed_urls: u64,
}

impl UrlFilterCounts {
    pub fn record(&mut self, outcome: UrlClassification) -> Option<&'static str> {
        match outcome {
            UrlClassification::Accepted(kind) => Some(kind),
            UrlClassification::Unmatched => None,
            UrlClassification::Disallowed => {
                self.filtered_disallowed_urls = self.filtered_disallowed_urls.saturating_add(1);
                None
            }
            UrlClassification::Overlong => {
                self.filtered_overlong_urls = self.filtered_overlong_urls.saturating_add(1);
                None
            }
        }
    }

    pub fn merge(&mut self, other: Self) {
        self.filtered_overlong_urls = self
            .filtered_overlong_urls
            .saturating_add(other.filtered_overlong_urls);
        self.filtered_disallowed_urls = self
            .filtered_disallowed_urls
            .saturating_add(other.filtered_disallowed_urls);
    }
}

/// Open a `.gz` file wrapped in `MultiGzDecoder` with a 1 MiB read buffer.
pub fn open_gz_file(
    path: &Path,
) -> Result<BufReader<MultiGzDecoder<BufReader<File>>>, CompilerError> {
    let f = File::open(path).map_err(|e| CompilerError::io(path.display().to_string(), e))?;
    let fbuf = BufReader::with_capacity(1 << 20, f);
    let gz = MultiGzDecoder::new(fbuf);
    Ok(BufReader::with_capacity(1 << 20, gz))
}

/// Drain a `MultiGzDecoder` (or any reader wrapping it) to validated EOF so
/// truncated or corrupt gzip trailers never pass silently.
pub fn drain_to_eof<R: Read>(mut reader: R, path: &Path) -> Result<(), CompilerError> {
    io::copy(&mut reader, &mut io::sink())
        .map_err(|e| CompilerError::io(path.display().to_string(), e))?;
    Ok(())
}

/// Read exactly `buf.len()` bytes from `reader`, returning `Ok(false)` ONLY
/// when EOF occurs cleanly before the first byte. Any partial header (`1..buf.len()`
/// bytes before EOF) returns `Err(io::ErrorKind::UnexpectedEof)`.
pub fn read_exact_or_clean_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<bool> {
    if buf.is_empty() {
        return Ok(true);
    }
    loop {
        match reader.read(&mut buf[..1]) {
            Ok(0) => return Ok(false),
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    if buf.len() > 1 {
        reader.read_exact(&mut buf[1..])?;
    }
    Ok(true)
}

/// Compute the lowercase hex SHA-256 digest of a local file using a 1 MiB streaming buffer.
pub fn sha256_file(path: &Path) -> Result<String, CompilerError> {
    let path_str = path.display().to_string();
    let mut file = File::open(path).map_err(|e| CompilerError::io(&path_str, e))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| CompilerError::io(&path_str, e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Atomically write `bytes` to `path` via a unique temp file in the same directory.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), CompilerError> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| CompilerError::io(parent.display().to_string(), e))?;
    }
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("atlas_tmp");
    let tmp_path = path.with_file_name(format!(".{file_name}.tmp.{pid}.{seq}"));
    fs::write(&tmp_path, bytes)
        .map_err(|e| CompilerError::io(tmp_path.display().to_string(), e))?;
    fs::rename(&tmp_path, path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        CompilerError::io(path.display().to_string(), e)
    })?;
    Ok(())
}

/// Read current process RSS in KiB without `unsafe` by invoking `/bin/ps`.
pub fn read_current_rss_kb() -> Option<u64> {
    let pid = std::process::id().to_string();
    let out = Command::new("/bin/ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.trim().parse::<u64>().ok()
}

/// Map a MusicBrainz `artist.type` integer ID to the Atlas v1 lowercase type label.
pub const fn mb_artist_type_name(ty: i32) -> Option<&'static str> {
    match ty {
        1 => Some("person"),
        2 => Some("group"),
        3 => Some("other"),
        4 => Some("character"),
        5 => Some("orchestra"),
        6 => Some("choir"),
        _ => None,
    }
}

/// Format an optional MusicBrainz partial date (`YYYY`, `YYYY-MM`, or `YYYY-MM-DD`).
pub fn format_mb_date(y: Option<i32>, m: Option<i32>, d: Option<i32>) -> Option<String> {
    let year = y.filter(|&v| v > 0)?;
    match (
        m.filter(|&v| (1..=12).contains(&v)),
        d.filter(|&v| (1..=31).contains(&v)),
    ) {
        (Some(mo), Some(dy)) => Some(format!("{year:04}-{mo:02}-{dy:02}")),
        (Some(mo), None) => Some(format!("{year:04}-{mo:02}")),
        _ => Some(format!("{year:04}")),
    }
}

/// Strip Discogs numeric disambiguation suffix `" (N)"` from an artist name.
pub fn strip_discogs_disambig(name: &str) -> &str {
    let trimmed = name.trim_end();
    if let Some(without_close) = trimmed.strip_suffix(')')
        && let Some(open_idx) = without_close.rfind(" (")
    {
        let digits = &without_close[open_idx + 2..];
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            return &without_close[..open_idx];
        }
    }
    trimmed
}

/// Canonical source priority for deterministic tie-breaks (`m:` < `dm:` < `dr:`).
pub fn album_source_priority(id: &str) -> u8 {
    if id.starts_with("m:") {
        0
    } else if id.starts_with("dm:") {
        1
    } else if id.starts_with("dr:") {
        2
    } else {
        3
    }
}

fn check_classified_url(kind: &'static str, url: &str) -> UrlClassification {
    if !is_allowlisted_outbound_url(kind, url) {
        return UrlClassification::Disallowed;
    }
    if url.len() > MAX_URL_BYTES_EMIT {
        return UrlClassification::Overlong;
    }
    UrlClassification::Accepted(kind)
}

/// Classify a MusicBrainz release-group URL link type and return the explicit
/// accept/filter reason so overlong or disallowed URLs are never dropped silently.
pub fn classify_mb_rg_url_detailed(link_type: u32, url: &str) -> UrlClassification {
    let lower = url.to_ascii_lowercase();
    let kind = if link_type == 90 || lower.contains("discogs.com") {
        "discogs"
    } else if link_type == 353 || lower.contains("wikidata.org") {
        "wikidata"
    } else if link_type == 284 || lower.contains("allmusic.com") {
        "allmusic"
    } else if lower.contains("bandcamp.com") {
        "bandcamp"
    } else if link_type == 287 {
        "official_homepage"
    } else if link_type == 89 || lower.contains("wikipedia.org") {
        "wikipedia"
    } else {
        return UrlClassification::Unmatched;
    };
    check_classified_url(kind, url)
}

/// Classify a MusicBrainz release-group URL link type and validate against the
/// frozen Atlas v1 outbound `https://` URL allowlist (`<= 1,024 B`).
pub fn classify_mb_rg_url(link_type: u32, url: &str) -> Option<&'static str> {
    match classify_mb_rg_url_detailed(link_type, url) {
        UrlClassification::Accepted(kind) => Some(kind),
        _ => None,
    }
}

/// Classify a MusicBrainz release-level URL link type with explicit filter reason.
pub fn classify_mb_rel_url_detailed(link_type: u32, url: &str) -> UrlClassification {
    let lower = url.to_ascii_lowercase();
    let kind = if lower.contains("bandcamp.com") {
        "bandcamp"
    } else if link_type == 755 || lower.contains("allmusic.com") {
        "allmusic"
    } else if link_type == 76 || lower.contains("discogs.com") {
        "discogs"
    } else {
        return UrlClassification::Unmatched;
    };
    check_classified_url(kind, url)
}

/// Classify a MusicBrainz release-level URL link type and validate against the allowlist.
pub fn classify_mb_rel_url(link_type: u32, url: &str) -> Option<&'static str> {
    match classify_mb_rel_url_detailed(link_type, url) {
        UrlClassification::Accepted(kind) => Some(kind),
        _ => None,
    }
}

/// Classify a MusicBrainz artist-level URL link type with explicit filter reason.
pub fn classify_mb_artist_url_detailed(link_type: u32, url: &str) -> UrlClassification {
    let lower = url.to_ascii_lowercase();
    let kind = if link_type == 180 || lower.contains("discogs.com") {
        "discogs"
    } else if link_type == 352 || lower.contains("wikidata.org") {
        "wikidata"
    } else if link_type == 283 || lower.contains("allmusic.com") {
        "allmusic"
    } else if link_type == 718 || lower.contains("bandcamp.com") {
        "bandcamp"
    } else if link_type == 183 {
        "official_homepage"
    } else if link_type == 179 || lower.contains("wikipedia.org") {
        "wikipedia"
    } else {
        return UrlClassification::Unmatched;
    };
    check_classified_url(kind, url)
}

/// Classify a MusicBrainz artist-level URL link type and validate against the allowlist.
pub fn classify_mb_artist_url(link_type: u32, url: &str) -> Option<&'static str> {
    match classify_mb_artist_url_detailed(link_type, url) {
        UrlClassification::Accepted(kind) => Some(kind),
        _ => None,
    }
}

/// Priority ordering for allowlisted URL categories (used when sorting/capping at 64).
pub fn url_category_priority(kind: &str) -> u8 {
    match kind {
        "official_homepage" => 0,
        "bandcamp" => 1,
        "discogs" => 2,
        "wikidata" => 3,
        "wikipedia" => 4,
        "allmusic" => 5,
        _ => 6,
    }
}

/// Convert a MusicBrainz `link_type.name` string into a clean `snake_case` key.
pub fn slugify_link_kind(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut prev_sep = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            if prev_sep && !out.is_empty() {
                out.push('_');
            }
            prev_sep = false;
            out.push(ch.to_ascii_lowercase());
        } else {
            prev_sep = true;
        }
    }
    out
}

/// Parse a 4-digit year (`1000..=2100`) from the start of a string.
pub fn parse_year_prefix(s: &str) -> Option<i32> {
    let b = s.trim().as_bytes();
    if b.len() >= 4
        && b[..4].iter().all(u8::is_ascii_digit)
        && let Ok(text) = std::str::from_utf8(&b[..4])
        && let Ok(y) = text.parse::<i32>()
        && (1000..=2100).contains(&y)
    {
        return Some(y);
    }
    None
}

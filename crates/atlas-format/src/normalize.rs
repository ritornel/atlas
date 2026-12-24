use icu_casemap::CaseMapper;
use icu_normalizer::ComposingNormalizer;
use icu_properties::CodePointMapData;
use icu_properties::props::{GeneralCategory, GeneralCategoryGroup};

use serde::{Deserialize, Serialize};

use crate::AtlasFormatError;
use crate::caps::{MAX_TITLE_ARTIST_BYTES_EMIT, MAX_TITLE_NAME_BYTES_EMIT, MAX_URL_BYTES_PARSE};

const MB_BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789._";

/// Decode a MusicBrainz 28-character modified Base64 DiscID (`A-Za-z0-9._`,
/// padding `-`) into its exact 20-byte SHA-1 key.
///
/// Rejects wrong length, out-of-alphabet characters, invalid padding, or
/// non-zero unused pad bits.
pub fn decode_discid(disc_id: &str) -> Result<[u8; 20], AtlasFormatError> {
    let bytes = disc_id.as_bytes();
    if bytes.len() != 28 {
        return Err(AtlasFormatError::InvalidDiscId(format!(
            "DiscID length {} != 28",
            bytes.len()
        )));
    }
    if bytes[27] != b'-' {
        return Err(AtlasFormatError::InvalidDiscId(
            "DiscID must end with '-' padding".into(),
        ));
    }

    let mut vals = [0u8; 27];
    for (i, &b) in bytes[..27].iter().enumerate() {
        vals[i] = decode_mb_b64_char(b).ok_or_else(|| {
            AtlasFormatError::InvalidDiscId(format!("invalid character at position {i}"))
        })?;
    }
    // 20 bytes = 160 bits = 26 * 6 + 4 bits; lowest 2 bits of symbol 26 must be 0.
    if (vals[26] & 0x03) != 0 {
        return Err(AtlasFormatError::InvalidDiscId(
            "non-zero trailing pad bits in DiscID".into(),
        ));
    }

    let mut out = [0u8; 20];
    for chunk_idx in 0..6 {
        let v = &vals[chunk_idx * 4..chunk_idx * 4 + 4];
        let group = (u32::from(v[0]) << 18)
            | (u32::from(v[1]) << 12)
            | (u32::from(v[2]) << 6)
            | u32::from(v[3]);
        out[chunk_idx * 3] = ((group >> 16) & 0xFF) as u8;
        out[chunk_idx * 3 + 1] = ((group >> 8) & 0xFF) as u8;
        out[chunk_idx * 3 + 2] = (group & 0xFF) as u8;
    }
    let last_group =
        (u32::from(vals[24]) << 18) | (u32::from(vals[25]) << 12) | (u32::from(vals[26]) << 6);
    out[18] = ((last_group >> 16) & 0xFF) as u8;
    out[19] = ((last_group >> 8) & 0xFF) as u8;
    Ok(out)
}

/// Encode a 20-byte SHA-1 TOC digest into MusicBrainz's 28-character modified
/// Base64 DiscID (<https://musicbrainz.org/doc/Disc_ID_Calculation>).
pub fn encode_discid(digest: &[u8; 20]) -> String {
    let sym = |idx: u32| -> char { char::from(MB_BASE64_ALPHABET[(idx & 63) as usize]) };
    let mut text = String::with_capacity(28);
    for chunk in digest.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let group = (b0 << 16) | (b1 << 8) | b2;
        text.push(sym(group >> 18));
        text.push(sym(group >> 12));
        text.push(if chunk.len() > 1 {
            sym(group >> 6)
        } else {
            '-'
        });
        text.push(if chunk.len() > 2 { sym(group) } else { '-' });
    }
    text
}

const fn decode_mb_b64_char(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'.' => Some(62),
        b'_' => Some(63),
        _ => None,
    }
}

/// Normalize a barcode string according to the frozen Atlas v1 rule:
/// - strip all non-ASCII-digit characters
/// - strip leading `'0'` while length `> 12` (collapsing 13-digit 0-prefixed UPC-A)
/// - reject lengths `< 8` or `> 14`
pub fn normalize_barcode(raw: &str) -> Option<String> {
    let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
    let mut slice = digits.as_str();
    while slice.len() > 12 && slice.starts_with('0') {
        slice = &slice[1..];
    }
    if (8..=14).contains(&slice.len()) {
        Some(slice.to_string())
    } else {
        None
    }
}

/// Compute the 8-lowercase-hex-char title hash (`th`) for `id/barcode`:
/// first 4 bytes of `blake3(norm_unicode(title))`.
pub fn barcode_title_hash(title: &str) -> Option<String> {
    let norm = norm_unicode(title);
    if norm.is_empty() {
        return None;
    }
    let hash = blake3::hash(norm.as_bytes());
    Some(hex::encode(&hash.as_bytes()[..4]))
}

/// Match tier for `id/title` lookup keys, ordered from strictest to loosest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TitleMatchTier {
    Verbatim = 0,
    ParenStripped = 1,
    SubtitleStripped = 2,
    TrailingTypeStripped = 3,
}

/// Strip trailing `(...)` and `[...]` parenthetical segments strictly BEFORE
/// punctuation removal.
pub fn strip_trailing_parentheticals(raw: &str) -> &str {
    let mut cur = raw.trim();
    loop {
        let stripped = if let Some(inner) = cur.strip_suffix(')') {
            inner
                .rfind('(')
                .filter(|&open| !inner[open + 1..].contains(')'))
                .map(|open| cur[..open].trim_end())
        } else if let Some(inner) = cur.strip_suffix(']') {
            inner
                .rfind('[')
                .filter(|&open| !inner[open + 1..].contains(']'))
                .map(|open| cur[..open].trim_end())
        } else {
            None
        };
        match stripped {
            Some(next) if !next.is_empty() && next.len() < cur.len() => cur = next,
            _ => return cur,
        }
    }
}

/// Strip trailing non-parenthetical subtitle on `: `, ` - `, or ` / ` strictly
/// BEFORE punctuation removal.
pub fn strip_subtitle(raw: &str) -> &str {
    let base = strip_trailing_parentheticals(raw);
    let mut best_idx: Option<usize> = None;
    for delim in [": ", " - ", " / "] {
        if let Some(idx) = base.find(delim)
            && idx > 0
        {
            best_idx = Some(match best_idx {
                Some(prev) => prev.min(idx),
                None => idx,
            });
        }
    }
    match best_idx {
        Some(idx) => base[..idx].trim_end(),
        None => base,
    }
}

fn is_letter_or_number(ch: char) -> bool {
    const LETTER_OR_NUMBER: GeneralCategoryGroup =
        GeneralCategoryGroup::Letter.union(GeneralCategoryGroup::Number);
    let gc = CodePointMapData::<GeneralCategory>::new().get(ch);
    LETTER_OR_NUMBER.contains(gc)
}

/// Frozen v1 Unicode normalization (`norm_unicode`):
/// 1. Unicode NFKC
/// 2. Full Unicode case folding
/// 3. Replace every contiguous run of code points NOT in General Category `L`
///    (Letter) or `N` (Number) with a single ASCII space (`0x20`), then trim
///    leading and trailing ASCII spaces.
pub fn norm_unicode(input: &str) -> String {
    let nfkc = ComposingNormalizer::new_nfkc().normalize(input);
    let folded = CaseMapper::new().fold_string(&nfkc);

    let mut out = String::with_capacity(folded.len());
    let mut pending_space = false;
    for ch in folded.chars() {
        if is_letter_or_number(ch) {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(ch);
        } else {
            pending_space = true;
        }
    }
    out
}

/// Clamp a normalized UTF-8 string to `<= max_bytes` at the highest valid UTF-8
/// char boundary and re-trim any trailing ASCII space.
pub fn clamp_utf8_component(norm: &str, max_bytes: usize) -> String {
    if norm.len() <= max_bytes {
        return norm.trim_end_matches(' ').to_string();
    }
    let mut cut = max_bytes;
    while cut > 0 && !norm.is_char_boundary(cut) {
        cut -= 1;
    }
    norm[..cut].trim_end_matches(' ').to_string()
}

/// Build one canonical `id/title` key (`norm_artist || 0x1F || norm_title`),
/// guaranteed `<= 1,024` UTF-8 bytes. Returns `None` if either component is empty.
pub fn build_title_key(artist: &str, title: &str) -> Option<Vec<u8>> {
    let artist_norm = clamp_utf8_component(&norm_unicode(artist), MAX_TITLE_ARTIST_BYTES_EMIT);
    let title_norm = clamp_utf8_component(&norm_unicode(title), MAX_TITLE_NAME_BYTES_EMIT);
    join_normalized_title_key(&artist_norm, &title_norm)
}

fn join_normalized_title_key(artist_norm: &str, title_norm: &str) -> Option<Vec<u8>> {
    if artist_norm.is_empty() || title_norm.is_empty() {
        return None;
    }
    let mut key = Vec::with_capacity(artist_norm.len() + 1 + title_norm.len());
    key.extend_from_slice(artist_norm.as_bytes());
    key.push(0x1F);
    key.extend_from_slice(title_norm.as_bytes());
    Some(key)
}

/// Produce the compiler's deduplicated `id/title` keys, each hashed to a shard by itself, for
/// `(artist, raw_title)`: verbatim, parenthetical-stripped, and subtitle-stripped.
pub fn title_index_keys(artist: &str, raw_title: &str) -> Vec<Vec<u8>> {
    let artist_norm = clamp_utf8_component(&norm_unicode(artist), MAX_TITLE_ARTIST_BYTES_EMIT);
    if artist_norm.is_empty() {
        return Vec::new();
    }
    let variants = [
        raw_title,
        strip_trailing_parentheticals(raw_title),
        strip_subtitle(raw_title),
    ];
    let mut out = Vec::with_capacity(3);
    for v in variants {
        let title_norm = clamp_utf8_component(&norm_unicode(v), MAX_TITLE_NAME_BYTES_EMIT);
        if let Some(key) = join_normalized_title_key(&artist_norm, &title_norm)
            && !out.contains(&key)
        {
            out.push(key);
        }
    }
    out
}

/// Client-side trailing standalone release-type suffix strip (` ep`, ` lp`, ` single`)
/// applied to an already normalized and clamped title.
pub fn strip_trailing_release_type(norm_title: &str) -> Option<&str> {
    for suffix in [" ep", " lp", " single"] {
        if let Some(prefix) = norm_title.strip_suffix(suffix) {
            let trimmed = prefix.trim_end_matches(' ');
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

/// Produce the client's ordered Stage 4 query keys for `(artist, raw_title)`:
/// verbatim, parenthetical-stripped, subtitle-stripped, and client-side trailing
/// `ep` / `lp` / `single` fallback.
pub fn title_query_keys(artist: &str, raw_title: &str) -> Vec<(Vec<u8>, TitleMatchTier)> {
    let artist_norm = clamp_utf8_component(&norm_unicode(artist), MAX_TITLE_ARTIST_BYTES_EMIT);
    if artist_norm.is_empty() {
        return Vec::new();
    }

    let raw_variants = [
        (raw_title, TitleMatchTier::Verbatim),
        (
            strip_trailing_parentheticals(raw_title),
            TitleMatchTier::ParenStripped,
        ),
        (strip_subtitle(raw_title), TitleMatchTier::SubtitleStripped),
    ];

    let mut out: Vec<(Vec<u8>, TitleMatchTier)> = Vec::new();
    let mut norm_titles: Vec<String> = Vec::new();

    for (raw_v, tier) in raw_variants {
        let title_norm = clamp_utf8_component(&norm_unicode(raw_v), MAX_TITLE_NAME_BYTES_EMIT);
        if let Some(key) = join_normalized_title_key(&artist_norm, &title_norm)
            && !out.iter().any(|(k, _)| k == &key)
        {
            out.push((key, tier));
            norm_titles.push(title_norm);
        }
    }

    for nt in &norm_titles {
        if let Some(stripped) = strip_trailing_release_type(nt)
            && let Some(key) = join_normalized_title_key(&artist_norm, stripped)
            && !out.iter().any(|(k, _)| k == &key)
        {
            out.push((key, TitleMatchTier::TrailingTypeStripped));
        }
    }

    out
}

/// Validate an outbound display URL against the Atlas v1 `https://` allowlist.
pub fn is_allowlisted_outbound_url(kind: &str, url: &str) -> bool {
    if url.len() > MAX_URL_BYTES_PARSE || !url.starts_with("https://") {
        return false;
    }
    let rest = &url["https://".len()..];
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') || authority.contains('\\') {
        return false;
    }
    if url.bytes().any(|b| b < 0x21 || b == 0x7F) {
        return false;
    }
    let host = authority
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    let matches_domain = |domain: &str| -> bool {
        host == domain
            || host
                .strip_suffix(domain)
                .is_some_and(|prefix| prefix.ends_with('.'))
    };
    match kind {
        "discogs" => matches_domain("discogs.com"),
        "bandcamp" => matches_domain("bandcamp.com"),
        "wikidata" => matches_domain("wikidata.org"),
        "allmusic" => matches_domain("allmusic.com"),
        "wikipedia" => matches_domain("wikipedia.org"),
        "muziekweb" => matches_domain("muziekweb.nl"),
        "official_homepage" => host.contains('.') && !host.ends_with('.'),
        _ => false,
    }
}

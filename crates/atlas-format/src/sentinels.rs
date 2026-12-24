//! Special-purpose / sentinel artist IDs whose inverted credit and discography
//! lists are omitted (`"special_purpose": true`) to avoid unbounded fan-out.

/// MusicBrainz `Various Artists`.
pub const MB_VARIOUS_ARTISTS: &str = "89ad4ac3-39f7-470e-963a-56509c546377";
/// MusicBrainz `[unknown]`.
pub const MB_UNKNOWN: &str = "125ec42a-7229-4250-afc5-e057484327fe";
/// MusicBrainz `[no artist]`.
pub const MB_NO_ARTIST: &str = "eec63d3c-3b81-4ad4-b1e4-7c147d4d2b61";
/// MusicBrainz `[dialogue]`.
pub const MB_DIALOGUE: &str = "314e1c25-dde7-4e4d-b2f4-0a7b9f7c56dc";
/// MusicBrainz `[anonymous]`.
pub const MB_ANONYMOUS: &str = "f731ccc4-e22a-43af-a747-64213329e088";
/// MusicBrainz `[traditional]`.
pub const MB_TRADITIONAL: &str = "9be7f096-97ec-4615-8957-8d40b5dcbc41";
/// MusicBrainz `[data]`.
pub const MB_DATA: &str = "33cf029c-63b0-41a0-9855-be2a3665fb3b";

/// All special-purpose MusicBrainz artist MBIDs.
pub const SPECIAL_PURPOSE_MB_ARTISTS: &[&str] = &[
    MB_VARIOUS_ARTISTS,
    MB_UNKNOWN,
    MB_NO_ARTIST,
    MB_DIALOGUE,
    MB_ANONYMOUS,
    MB_TRADITIONAL,
    MB_DATA,
];

/// Discogs `Various`.
pub const DISCOGS_VARIOUS: u32 = 194;
/// Discogs `Unknown Artist`.
pub const DISCOGS_UNKNOWN_ARTIST: u32 = 355;
/// Discogs `No Artist`.
pub const DISCOGS_NO_ARTIST: u32 = 118_760;

/// All special-purpose Discogs artist IDs.
pub const SPECIAL_PURPOSE_DISCOGS_ARTISTS: &[u32] =
    &[DISCOGS_VARIOUS, DISCOGS_UNKNOWN_ARTIST, DISCOGS_NO_ARTIST];

/// Returns `true` if `mbid_or_key` (raw UUID or `a:`/`ma:` prefixed) is a
/// MusicBrainz special-purpose sentinel artist.
pub fn is_special_purpose_mb_artist(mbid_or_key: &str) -> bool {
    let raw = mbid_or_key
        .strip_prefix("a:")
        .or_else(|| mbid_or_key.strip_prefix("ma:"))
        .unwrap_or(mbid_or_key);
    SPECIAL_PURPOSE_MB_ARTISTS
        .iter()
        .any(|&sentinel| sentinel.eq_ignore_ascii_case(raw))
}

/// Returns `true` if `discogs_artist_id` is a Discogs special-purpose sentinel.
pub fn is_special_purpose_discogs_artist(discogs_artist_id: u32) -> bool {
    SPECIAL_PURPOSE_DISCOGS_ARTISTS.contains(&discogs_artist_id)
}

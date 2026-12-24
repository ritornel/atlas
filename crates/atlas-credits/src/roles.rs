//! HUB-SPEC.md §13.5 role splitting & classification and §15.1/§15.2
//! role-string formatting.
//!
//! All Discogs matches run in ASCII lowercase only with §4 Unicode 16.0.0 word
//! boundaries (`is_word_char`); MusicBrainz types and attributes are matched
//! verbatim.

use crate::normalise::{is_py_whitespace, is_word_char};

/// The nine credit classes of HUB-SPEC.md §1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RoleClass {
    Producer,
    Writer,
    Player,
    Recording,
    Mixing,
    Mastering,
    Artwork,
    Pressing,
    Business,
}

impl RoleClass {
    /// All nine classes in §1 order.
    pub const ALL: [Self; 9] = [
        Self::Producer,
        Self::Writer,
        Self::Player,
        Self::Recording,
        Self::Mixing,
        Self::Mastering,
        Self::Artwork,
        Self::Pressing,
        Self::Business,
    ];

    /// The five studio classes (`p`, `w`, `l`, `r`, `m`).
    pub const STUDIO: [Self; 5] = [
        Self::Producer,
        Self::Writer,
        Self::Player,
        Self::Recording,
        Self::Mixing,
    ];

    /// Wire code for the class (`p`, `w`, `l`, `r`, `m`, `M`, `a`, `x`, `b`).
    #[inline]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Producer => "p",
            Self::Writer => "w",
            Self::Player => "l",
            Self::Recording => "r",
            Self::Mixing => "m",
            Self::Mastering => "M",
            Self::Artwork => "a",
            Self::Pressing => "x",
            Self::Business => "b",
        }
    }

    /// Parse a single-character class code (`p`, `w`, `l`, `r`, `m`, `M`, `a`, `x`, `b`).
    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "p" => Some(Self::Producer),
            "w" => Some(Self::Writer),
            "l" => Some(Self::Player),
            "r" => Some(Self::Recording),
            "m" => Some(Self::Mixing),
            "M" => Some(Self::Mastering),
            "a" => Some(Self::Artwork),
            "x" => Some(Self::Pressing),
            "b" => Some(Self::Business),
            _ => None,
        }
    }

    /// Whether this class is one of the five studio classes.
    #[inline]
    pub const fn is_studio(self) -> bool {
        matches!(
            self,
            Self::Producer | Self::Writer | Self::Player | Self::Recording | Self::Mixing
        )
    }
}

/// §13.5 split a Discogs role text into `(role, detail)` pairs.
///
/// Splits at every `,` that is not inside brackets (a `,` is inside brackets
/// when reading forward from it finds `]` before any `[`). Pieces whose
/// trimmed role before `[` is empty are dropped.
pub fn split_discogs_role_text(text: &str) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    let mut seg_start = 0;
    for (idx, _) in text.match_indices(',') {
        if !comma_inside_brackets(&text[idx + 1..]) {
            push_discogs_piece(&text[seg_start..idx], &mut out);
            seg_start = idx + 1;
        }
    }
    push_discogs_piece(&text[seg_start..], &mut out);
    out
}

fn comma_inside_brackets(rest: &str) -> bool {
    for b in rest.bytes() {
        match b {
            b']' => return true,
            b'[' => return false,
            _ => {}
        }
    }
    false
}

fn push_discogs_piece<'a>(piece: &'a str, out: &mut Vec<(&'a str, &'a str)>) {
    let first_open = piece.find('[');
    let role_raw = first_open.map_or(piece, |idx| &piece[..idx]);
    let role = role_raw.trim_matches(is_py_whitespace);
    if role.is_empty() {
        return;
    }
    let detail = first_open
        .and_then(|open| {
            let after = &piece[open + 1..];
            after.rfind(']').map(|rel| &after[..rel])
        })
        .unwrap_or("");
    out.push((role, detail));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoleKind {
    Other,
    Player,
    Engineer,
    Design,
    Producer,
    Writer,
    Band,
}

#[inline]
fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

fn contains_word_start(haystack: &str, needle: &str) -> bool {
    let mut pos = 0;
    while let Some(rel) = haystack[pos..].find(needle) {
        let start = pos + rel;
        let boundary_before = haystack[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word_char(c));
        if boundary_before {
            return true;
        }
        pos = start + 1;
        while pos < haystack.len() && !haystack.is_char_boundary(pos) {
            pos += 1;
        }
    }
    false
}

fn contains_word_end(haystack: &str, needle: &str) -> bool {
    let mut pos = 0;
    while let Some(rel) = haystack[pos..].find(needle) {
        let start = pos + rel;
        let end = start + needle.len();
        let boundary_after = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !is_word_char(c));
        if boundary_after {
            return true;
        }
        pos = start + 1;
        while pos < haystack.len() && !haystack.is_char_boundary(pos) {
            pos += 1;
        }
    }
    false
}

fn contains_whole_word(haystack: &str, needle: &str) -> bool {
    let mut pos = 0;
    while let Some(rel) = haystack[pos..].find(needle) {
        let start = pos + rel;
        let end = start + needle.len();
        let boundary_before = haystack[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word_char(c));
        let boundary_after = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !is_word_char(c));
        if boundary_before && boundary_after {
            return true;
        }
        pos = start + 1;
        while pos < haystack.len() && !haystack.is_char_boundary(pos) {
            pos += 1;
        }
    }
    false
}

fn ends_with_word_start(haystack: &str, needle: &str) -> bool {
    haystack
        .strip_suffix(needle)
        .is_some_and(|prefix| prefix.chars().next_back().is_none_or(|c| !is_word_char(c)))
}

/// Match `post.?production` (where `.` matches any single non-`\n` scalar).
fn contains_post_production(haystack: &str) -> bool {
    let mut pos = 0;
    while let Some(rel) = haystack[pos..].find("post") {
        let after = &haystack[pos + rel + 4..];
        if after.starts_with("production") {
            return true;
        }
        if let Some(ch) = after.chars().next()
            && ch != '\n'
            && after[ch.len_utf8()..].starts_with("production")
        {
            return true;
        }
        pos = pos + rel + 1;
    }
    false
}

/// Match §13.5 role kind on an already ASCII-lowercased string.
fn classify_kind_lower(low: &str) -> RoleKind {
    // 1. other (exceptions that go before the patterns below)
    const OTHER_1: &[&str] = &[
        "copyright",
        "publish",
        "attribution",
        "sleeve notes",
        "reissue",
        "public relations",
        "publicity",
        "lighting",
        "camera",
        "cgi",
        "copyist",
        "concept by",
        "booklet editor",
        "score editor",
        "screenwriter",
        "handwriting",
        "set design",
        "costume",
        "director of photography",
        "choreograph",
        "luthier",
        "instrument builder",
        "script by",
        "adapted by",
        "administrator",
        "merchandis",
        "abridged by",
        "animation",
        "cinematograph",
        "collected by",
        "commissioned by",
        "footage",
        "gaffer",
        "librarian",
        "scenograph",
    ];
    const OTHER_1_WHOLE: &[&str] = &[
        "model",
        "misc",
        "other",
        "band",
        "advisor",
        "assemblage",
        "equipment",
        "grip",
        "tuner",
        "vj",
    ];
    if OTHER_1_WHOLE.contains(&low) || contains_any(low, OTHER_1) || contains_post_production(low) {
        return RoleKind::Other;
    }

    // 2. player (exceptions that go before the patterns below)
    const PLAYER_2: &[&str] = &[
        "concertmaster",
        "concert master",
        "chorusmaster",
        "chorus master",
        "choirmaster",
        "choir master",
        "lyricon",
    ];
    if ends_with_word_start(low, "recorder") || contains_any(low, PLAYER_2) {
        return RoleKind::Player;
    }

    // 3. engineer (exceptions that go before the patterns below)
    const ENG_3: &[&str] = &["sound design", "tracking", "overdub", "tape op"];
    if contains_any(low, ENG_3) {
        return RoleKind::Engineer;
    }

    // 4. design
    const DESIGN_4: &[&str] = &[
        "artwork",
        "art direction",
        "art by",
        "design",
        "photo",
        "layout",
        "illustrat",
        "cover",
        "paint",
        "graphic",
        "logo",
        "letter",
        "typograph",
        "drawing",
        "sleeve",
        "package",
        "packaging",
        "collage",
        "image",
        "calligraph",
        "lithograph",
        "screen printing",
    ];
    if low == "art" || contains_any(low, DESIGN_4) {
        return RoleKind::Design;
    }

    // 5. other
    const OTHER_5: &[&str] = &[
        "a&r",
        "a & r",
        "manage",
        "liner",
        "booking",
        "legal",
        "coordinat",
        "marketing",
        "executive",
        "supervis",
        "translat",
        "notes",
        "film",
        "video",
        "direct",
        "technician",
        "research",
        "compil",
        "contract",
        "arrang",
        "orchestrat",
        "conductor",
        "thanks",
        "hair",
        "stylist",
        "wardrobe",
        "makeup",
        "make-up",
        "crew",
        "author",
        "creative",
        "consult",
        "representation",
        "promotion",
        "project",
        "personnel",
        "text",
    ];
    if contains_any(low, OTHER_5) || contains_word_end(low, "tech") {
        return RoleKind::Other;
    }

    // 6. producer
    if low.contains("produc") {
        return RoleKind::Producer;
    }

    // 7. engineer
    const ENG_7: &[&str] = &[
        "engineer",
        "record",
        "mix",
        "master",
        "lacquer",
        "edit",
        "sound",
        "audio",
        "balance",
        "digital",
        "transfer",
        "assistant",
        "protools",
        "pro tools",
    ];
    if contains_any(low, ENG_7) {
        return RoleKind::Engineer;
    }

    // 8. writer
    const WRITER_8: &[&str] = &[
        "writ",
        "compos",
        "lyric",
        "songwriter",
        "words",
        "music by",
        "libret",
    ];
    if contains_any(low, WRITER_8) {
        return RoleKind::Writer;
    }

    // 9. band
    if low == "primary artist" {
        return RoleKind::Band;
    }

    RoleKind::Player
}

fn matches_pressing_lower(low: &str) -> bool {
    const PRESSING: &[&str] = &[
        "lacquer",
        "remaster",
        "re-master",
        "reissue",
        "transfer",
        "restor",
        "compil",
        "liner notes",
        "sleeve notes",
        "booklet editor",
        "research",
        "pressing",
        "direct metal",
        "curated by",
        "proofread",
    ];
    contains_any(low, PRESSING)
        || contains_whole_word(low, "cut")
        || contains_whole_word(low, "plated")
}

fn matches_business_lower(low: &str) -> bool {
    const BUSINESS: &[&str] = &[
        "manage",
        "booking",
        "legal",
        "artists and repertoire",
        "marketing",
        "coordinat",
        "executive",
        "product manager",
        "publicity",
        "public relations",
        "promotion",
        "representation",
        "administrat",
        "crew",
        "technician",
        "merchandis",
        "commissioned by",
        "librarian",
    ];
    const ANR: &[&str] = &["a&r", "a &r", "a& r", "a & r"];
    matches!(low, "advisor" | "equipment" | "tuner")
        || contains_any(low, BUSINESS)
        || ANR.iter().any(|pat| contains_word_end(low, pat))
        || contains_whole_word(low, "tech")
}

/// Whether an editor's detail says that they edited a book, and says nothing of sound.
fn is_of_a_book(detail_low: &str) -> bool {
    const BOOK: &[&str] = &["book", "book editor", "book edited by"];
    const SOUND: &[&str] = &[
        "audio",
        "music",
        "sound",
        "digital",
        "protools",
        "pro tools",
    ];
    BOOK.iter().any(|end| ends_with_word_start(detail_low, end)) && !contains_any(detail_low, SOUND)
}

/// §13.5 classify a Discogs `(role, detail)` pair into a `RoleClass` (or `None`).
pub fn classify_discogs_role(role: &str, detail: &str) -> Option<RoleClass> {
    let role_low = role.to_ascii_lowercase();
    let detail_low = detail.to_ascii_lowercase();
    let mut both_low = String::with_capacity(role_low.len() + 1 + detail_low.len());
    both_low.push_str(&role_low);
    both_low.push(' ');
    both_low.push_str(&detail_low);

    let orig_kind = classify_kind_lower(&role_low);
    let pressing_target = if matches!(
        orig_kind,
        RoleKind::Player | RoleKind::Writer | RoleKind::Design
    ) {
        role_low.as_str()
    } else {
        both_low.as_str()
    };
    if matches_pressing_lower(pressing_target) {
        return Some(RoleClass::Pressing);
    }

    let (eff_role, found) = if contains_any(&detail_low, &["executive", "photo", "publicity"]) {
        (detail_low.as_str(), classify_kind_lower(&detail_low))
    } else {
        (role_low.as_str(), orig_kind)
    };

    match found {
        RoleKind::Producer => {
            if contains_any(&both_low, &["assist", "asst", "coordinat"]) {
                Some(RoleClass::Business)
            } else {
                Some(RoleClass::Producer)
            }
        }
        RoleKind::Engineer => {
            if both_low.contains("master") {
                Some(RoleClass::Mastering)
            } else if contains_word_start(&both_low, "mix") || both_low.contains("remix") {
                Some(RoleClass::Mixing)
            } else if matches!(eff_role, "editor" | "edited by") && is_of_a_book(&detail_low) {
                Some(RoleClass::Pressing)
            } else {
                Some(RoleClass::Recording)
            }
        }
        RoleKind::Other => {
            if contains_any(eff_role, &["arrang", "orchestrat", "conduct"]) {
                Some(RoleClass::Player)
            } else if matches_business_lower(eff_role) {
                Some(RoleClass::Business)
            } else {
                None
            }
        }
        RoleKind::Design => Some(RoleClass::Artwork),
        RoleKind::Writer => Some(RoleClass::Writer),
        RoleKind::Player => Some(RoleClass::Player),
        RoleKind::Band => None,
    }
}

/// Split a `|`-separated MusicBrainz `attributes` column, dropping empty tokens
/// and preserving repetitions.
pub fn split_mb_attributes(attributes: &str) -> Vec<&str> {
    attributes.split('|').filter(|s| !s.is_empty()).collect()
}

/// §13.5 classify a MusicBrainz relationship verbatim by `type` and `attributes`.
pub fn classify_mb_relation(rel_type: &str, attributes: &[&str]) -> Option<RoleClass> {
    if attributes.contains(&"executive") {
        return Some(RoleClass::Business);
    }
    match rel_type {
        "producer" => Some(RoleClass::Producer),
        "writer" | "composer" | "lyricist" | "librettist" | "translator" => Some(RoleClass::Writer),
        "instrument"
        | "vocal"
        | "performer"
        | "programming"
        | "performing orchestra"
        | "conductor"
        | "chorus master"
        | "concertmaster"
        | "arranger"
        | "instrument arranger"
        | "vocal arranger"
        | "orchestrator" => Some(RoleClass::Player),
        "engineer" | "recording" | "editor" | "audio" | "sound" | "field recordist" | "balance" => {
            Some(RoleClass::Recording)
        }
        "mix" | "remixer" | "mix-DJ" => Some(RoleClass::Mixing),
        "mastering" => Some(RoleClass::Mastering),
        "lacquer cut" | "transfer" | "compiler" | "liner notes" => Some(RoleClass::Pressing),
        "photography"
        | "design"
        | "design/illustration"
        | "artwork"
        | "art direction"
        | "graphic design"
        | "illustration" => Some(RoleClass::Artwork),
        "artists and repertoire" | "legal representation" | "booking" | "instrument technician" => {
            Some(RoleClass::Business)
        }
        _ => None,
    }
}

/// §15.2 format a MusicBrainz relationship role string: `type`, or
/// `type: attr1, attr2` with empty tokens dropped, repetitions kept, and
/// attributes sorted in Unicode scalar order.
pub fn format_mb_role_string(rel_type: &str, attributes: &[&str]) -> String {
    if attributes.is_empty() {
        return rel_type.to_owned();
    }
    let mut sorted: Vec<&str> = attributes.to_vec();
    sorted.sort_unstable();
    let mut out = String::with_capacity(rel_type.len() + 2 + sorted.len() * 8);
    out.push_str(rel_type);
    out.push_str(": ");
    for (idx, attr) in sorted.iter().enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        out.push_str(attr);
    }
    out
}

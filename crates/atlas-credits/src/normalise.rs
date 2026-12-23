//! HUB-SPEC.md §4 title normalisation and Unicode 16.0.0 character
//! helpers, pinned via ICU4X `=2.0.0`.

use icu_casemap::CaseMapper;
use icu_normalizer::DecomposingNormalizer;
use icu_properties::CodePointMapData;
use icu_properties::props::{CanonicalCombiningClass, GeneralCategory, GeneralCategoryGroup};

/// §4.4.5 word character (`_` or General_Category `L*` / `N*`, matching
/// Python 3.14's `c == '_' or c.isalnum()` at Unicode 16.0.0).
#[inline]
pub fn is_word_char(c: char) -> bool {
    if c == '_' {
        return true;
    }
    let category = CodePointMapData::<GeneralCategory>::new().get(c);
    GeneralCategoryGroup::Letter.contains(category)
        || GeneralCategoryGroup::Number.contains(category)
}

/// General_Category `Nd` (Decimal_Number) at Unicode 16.0.0.
#[inline]
pub fn is_decimal(c: char) -> bool {
    CodePointMapData::<GeneralCategory>::new().get(c) == GeneralCategory::DecimalNumber
}

/// §4 / §13.4 whitespace: the exact 29 characters matching Python's `str.isspace()`
/// (`White_Space` plus `U+001C..=U+001F`).
#[inline]
pub const fn is_py_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'..='\u{000D}'
            | '\u{001C}'..='\u{001F}'
            | '\u{0020}'
            | '\u{0085}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
    )
}

/// §13.3 / §13.4 digit: Numeric_Type `Decimal` or `Digit` at Unicode 16.0.0,
/// matching Python 3.14's `str.isdigit()`.
#[inline]
pub fn is_py_isdigit(c: char) -> bool {
    if is_decimal(c) {
        return true;
    }
    // All 128 Unicode 16.0.0 code points with Numeric_Type=Digit and
    // General_Category != Nd (verified exhaustively against Python 3.14.6).
    matches!(
        c,
        '\u{00B2}'..='\u{00B3}'
            | '\u{00B9}'
            | '\u{1369}'..='\u{1371}'
            | '\u{19DA}'
            | '\u{2070}'
            | '\u{2074}'..='\u{2079}'
            | '\u{2080}'..='\u{2089}'
            | '\u{2460}'..='\u{2468}'
            | '\u{2474}'..='\u{247C}'
            | '\u{2488}'..='\u{2490}'
            | '\u{24EA}'
            | '\u{24F5}'..='\u{24FD}'
            | '\u{24FF}'
            | '\u{2776}'..='\u{277E}'
            | '\u{2780}'..='\u{2788}'
            | '\u{278A}'..='\u{2792}'
            | '\u{10A40}'..='\u{10A43}'
            | '\u{10E60}'..='\u{10E68}'
            | '\u{11052}'..='\u{1105A}'
            | '\u{1F100}'..='\u{1F10A}'
    )
}

/// §13.4 letter: General_Category `Lu`, `Ll`, `Lt`, `Lm` or `Lo` at Unicode 16.0.0,
/// matching Python 3.14's `str.isalpha()`.
#[inline]
pub fn is_py_isalpha(c: char) -> bool {
    let category = CodePointMapData::<GeneralCategory>::new().get(c);
    GeneralCategoryGroup::Letter.contains(category)
}

/// Full default (non-Turkic) Unicode 16.0.0 case folding (Python `str.casefold()`).
pub fn casefold(text: &str) -> String {
    CaseMapper::new().fold_string(text).into_owned()
}

/// Full default Unicode 16.0.0 lowercase mapping (Python `str.lower()`).
pub fn lowercase_default(text: &str) -> String {
    if let Ok(lang) = "und".parse() {
        CaseMapper::new()
            .lowercase_to_string(text, &lang)
            .into_owned()
    } else {
        text.to_lowercase()
    }
}

/// §13.7 Discogs numbering suffix strip: remove at most one trailing
/// ` (<ASCII digits>)` (space `U+0020`, `(`, one or more `0-9`, `)`).
pub fn clean_discogs_spelling(spelling: &str) -> &str {
    if let Some(without_close) = spelling.strip_suffix(')')
        && let Some((base, digits)) = without_close.rsplit_once(" (")
        && !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
    {
        return base;
    }
    spelling
}

/// §4.4 `P(text)`, the plain form.
pub fn plain(mut s: &str) -> String {
    if let Some((base, digits)) = s.strip_suffix(')').and_then(|v| v.rsplit_once(" ("))
        && !digits.is_empty()
        && digits.chars().all(is_decimal)
    {
        s = base;
    }
    let expanded = s.replace('&', "and");
    let decomposed = DecomposingNormalizer::new_nfkd().normalize(&expanded);
    let mut folded = CaseMapper::new().fold_string(&decomposed).into_owned();
    let ccc = CodePointMapData::<CanonicalCombiningClass>::new();
    folded.retain(|c| ccc.get(c) == CanonicalCombiningClass::NotReordered);
    let mut words = folded
        .split(|c| !is_word_char(c))
        .filter(|w| !w.is_empty())
        .peekable();
    let first = words.next().unwrap_or_default();
    let mut result = String::with_capacity(folded.len());
    if first != "the" || words.peek().is_none() {
        result.push_str(first);
    }
    result.extend(words);
    result
}

/// §4 case-ignoring character projection for ASCII keywords (`re.IGNORECASE`).
#[inline]
const fn search_char(c: char) -> char {
    match c {
        'İ' | 'ı' => 'i',
        'ſ' => 's',
        'K' => 'k',
        _ => c.to_ascii_lowercase(),
    }
}

fn literal_at_word_end(s: &str, literal: &str) -> Option<usize> {
    let mut chars = s.chars();
    for expected in literal.chars() {
        if search_char(chars.next()?) != expected {
            return None;
        }
    }
    let end = s.len() - chars.as_str().len();
    (!chars.next().is_some_and(is_word_char)).then_some(end)
}

fn version_label(content: &str) -> Option<String> {
    const VERSIONS: &[&str] = &[
        "remix",
        "re-mix",
        "mix",
        "live",
        "demo",
        "acoustic",
        "instrumental",
        "session",
        "outtake",
        "rough",
        "dub",
        "alternate",
        "edit",
        "commentary",
        "version",
        "reprise",
    ];
    const EXCEPTIONS: &[&str] = &[
        "remaster",
        "album version",
        "album mix",
        "lp version",
        "lp mix",
        "original version",
        "original mix",
        "explicit version",
        "explicit mix",
        "clean version",
        "clean mix",
    ];
    let search: String = content.chars().map(search_char).collect();
    if EXCEPTIONS.iter().any(|exc| search.contains(exc)) {
        return None;
    }
    for (i, c) in content.char_indices() {
        if !is_word_char(c) || content[..i].ends_with(is_word_char) {
            continue;
        }
        for version in VERSIONS {
            if let Some(len) = literal_at_word_end(&content[i..], version) {
                return Some(match *version {
                    "mix" | "remix" | "re-mix" => plain(content),
                    _ => lowercase_default(&content[i..i + len]),
                });
            }
        }
    }
    None
}

/// §4 `N(title)`: normalise a raw track title (or `None` -> `""`).
pub fn normalise_title(title: Option<&str>) -> String {
    let mut s = title.unwrap_or_default();
    for (i, c) in s.char_indices() {
        if is_py_whitespace(c) {
            let after = &s[i + c.len_utf8()..];
            if ["feat", "ft", "featuring"]
                .iter()
                .any(|tag| literal_at_word_end(after, tag).is_some())
            {
                s = s[..i].trim_end_matches(is_py_whitespace);
                break;
            }
        }
    }
    let mut version = None;
    while let Some(group) = s
        .trim_end_matches(is_py_whitespace)
        .strip_suffix([')', ']'])
    {
        let Some(start) = group.rfind(['(', '[', ')', ']']) else {
            break;
        };
        let base = group[..start].trim_end_matches(is_py_whitespace);
        if base.is_empty() || !group[start..].starts_with(['(', '[']) {
            break;
        }
        if let Some(next) = version_label(&group[start + 1..]) {
            version = Some(next);
        }
        s = base;
    }
    let mut result = plain(s);
    if let Some(label) = version {
        result.push('|');
        result.push_str(&label);
    }
    result
}

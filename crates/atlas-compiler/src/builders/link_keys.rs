//! What is left of a name or a title for `link_steps` to compare. The steps were
//! measured with exactly these, so a change here makes links that nobody has judged.

use std::borrow::Cow;
use std::hash::{DefaultHasher, Hash, Hasher};

use icu_normalizer::{ComposingNormalizer, DecomposingNormalizer};
use icu_properties::CodePointMapData;
use icu_properties::props::{GeneralCategory, GeneralCategoryGroup};
use regex::Regex;

use crate::error::CompilerError;

const ORDINALS: [&str; 10] = [
    "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten",
];
const ROMAN: [&str; 10] = ["i", "ii", "iii", "iv", "v", "vi", "vii", "viii", "ix", "x"];

/// The patterns, compiled once.
#[derive(Debug)]
pub struct Keys {
    guest: Regex,
    remaster: Regex,
    bracket: Regex,
    format: Regex,
    edition: Regex,
    number_suffix: Regex,
    article: Regex,
    has_part: Regex,
    before_part: Regex,
    after_part: Regex,
    number: Regex,
    volume: Regex,
    versions: [Regex; 6],
    not_alnum: Regex,
    zeros: Regex,
    barcode: Regex,
}

/// `\s`, `\d` and `\b` know ASCII alone, as where the steps were measured.
fn pattern(raw: &str) -> Result<Regex, CompilerError> {
    let ascii = raw
        .replace(r"\s", r"[\t\n\f\r ]")
        .replace(r"\d", "[0-9]")
        .replace(r"\b", r"(?-u:\b)");
    Regex::new(&ascii).map_err(|e| CompilerError::InvalidArgs(format!("link_keys: {e}")))
}

fn category_in(c: char, group: GeneralCategoryGroup) -> bool {
    group.contains(CodePointMapData::<GeneralCategory>::new().get(c))
}

/// One letter for one, so that a final sigma stays a sigma.
fn lower(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    c.to_lowercase().next().unwrap_or(c)
}

fn without_marks(text: &str) -> Cow<'_, str> {
    if text.is_ascii() {
        return Cow::Borrowed(text);
    }
    let mut parts = DecomposingNormalizer::new_nfd()
        .normalize(text)
        .into_owned();
    parts.retain(|c| !category_in(c, GeneralCategoryGroup::Mark));
    let composed = ComposingNormalizer::new_nfc().normalize(&parts);
    Cow::Owned(composed.into_owned())
}

/// Letters and digits in lower case, without accents. If there are none, the text.
pub fn letters(text: &str) -> String {
    let alnum = GeneralCategoryGroup::Letter.union(GeneralCategoryGroup::Number);
    let spelt = if text.contains('&') {
        &text.replace('&', "and")
    } else {
        text
    };
    let kept = |c: &char| c.is_ascii_alphanumeric() || (!c.is_ascii() && category_in(*c, alnum));
    let kept: String = without_marks(spelt)
        .chars()
        .map(lower)
        .filter(kept)
        .collect();
    if kept.is_empty() {
        return text.trim_matches(' ').chars().map(lower).collect();
    }
    kept
}

pub fn hash(what: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    what.hash(&mut hasher);
    hasher.finish()
}

impl Keys {
    pub fn new() -> Result<Self, CompilerError> {
        Ok(Self {
            guest: pattern(r"(?i)\s*[\(\[]\s*(feat|ft|featuring|with)\b[^\)\]]*[\)\]]")?,
            remaster: pattern(concat!(
                r"(?i)\s*[-–(\[]+\s*(\d{4}\s*[-–]?\s*)?(digital(ly)?\s+)?remaster(ed)?\b",
                r"[^\)\]]*[\)\]]?\s*$"
            ))?,
            bracket: pattern(r"\s*[\(\[][^\(\[]*[\)\]]\s*$")?,
            format: pattern(r"(?i)\s+(e\.?p\.?|single|lp)\s*$")?,
            edition: pattern(concat!(
                r"(?i)\s+[-–:]\s+[^-–:]*\b(edition|version|deluxe|remaster(ed)?|expanded",
                r"|anniversary|bonus|single|ep)\b.*$"
            ))?,
            number_suffix: pattern(r"(, The)?( \(\d+\))?$")?,
            article: pattern(r"(?i)^the\s+")?,
            has_part: pattern(r"[:–] | - ")?,
            before_part: pattern(r"^.*[:–] |^.* - ")?,
            after_part: pattern(r"([:–] | - ).*$")?,
            number: pattern(r"\d+")?,
            volume: pattern(concat!(
                r"\b(vol|volume|volumen|part|pt|teil|chapter|book|disc|disk|cd|no|nr|series|act)",
                r"\b[\s\.:#]*(\d+|[ivx]+|one|two|three|four|five|six|seven|eight|nine|ten)\b"
            ))?,
            versions: [
                pattern(r"\b(live|en vivo|ao vivo|en directo|en concert|in concert)\b")?,
                pattern(r"\b(remix|remixes|remixed|mix|rework|edit)\b")?,
                pattern(r"\b(acoustic|unplugged)\b")?,
                pattern(r"\b(instrumental|instrumentals|karaoke|tribute)\b")?,
                pattern(r"\b(demo|demos)\b")?,
                pattern(r"\b(sped up|slowed|nightcore|8d)\b")?,
            ],
            not_alnum: pattern(r"[^A-Za-z0-9]")?,
            zeros: pattern(r"(^|[A-Z])0+([0-9])")?,
            barcode: pattern(r"^[0-9 \-\.]+$")?,
        })
    }

    /// An artist or a label, without "The" and without Discogs's number.
    pub fn name(&self, name: &str) -> String {
        let bare = self.number_suffix.replace(name, "");
        letters(&self.article.replace(&bare, ""))
    }

    /// A track title, without its guests and without the note of a remaster.
    pub fn track(&self, title: &str) -> String {
        let mut title = title.to_owned();
        if title.contains(['(', '[']) {
            title = self.guest.replace_all(&title, "").into_owned();
        }
        if title.to_lowercase().contains("remaster") {
            title = self.remaster.replace(&title, "").into_owned();
        }
        letters(&title)
    }

    fn unbracketed(&self, title: &str) -> String {
        if !title.contains([')', ']']) {
            return title.to_owned();
        }
        let once = self.bracket.replace(title, "");
        self.bracket.replace(&once, "").into_owned()
    }

    /// An album title without what editions add at its end.
    fn loose(&self, title: &str) -> String {
        letters(&self.format.replace(&self.unbracketed(title), ""))
    }

    /// Every key of an album title and how far it is from the title: 0 the title
    /// itself, 1 without its end or one half of "A = B", 2 one part of it.
    pub fn album(&self, title: &str, halves: usize) -> Vec<(u64, u8)> {
        let mut keys = vec![(letters(title), 0), (self.loose(title), 1)];
        let has_part = title.contains(['-', '–', ':']);
        if has_part {
            let edition = self.unbracketed(title);
            keys.push((letters(&self.edition.replace(&edition, "")), 1));
        } else if title.contains([')', ']']) {
            keys.push((letters(&self.unbracketed(title)), 1));
        }
        if title.contains(" = ") {
            let parts = title.split(" = ").take(halves);
            keys.extend(parts.map(|part| (self.loose(part), 1)));
        }
        if title.contains(" / ") {
            let parts = title.split(" / ").take(2);
            keys.extend(parts.map(|part| (self.loose(part), 2)));
        }
        if has_part && self.has_part.is_match(title) {
            keys.push((self.loose(&self.before_part.replace(title, "")), 2));
            keys.push((self.loose(&self.after_part.replace(title, "")), 2));
        }
        keys.retain(|(key, _)| !key.is_empty());
        keys.into_iter()
            .map(|(key, kind)| (hash(key), kind))
            .collect()
    }

    /// The numbers in an album title.
    pub fn numbers(&self, title: &str) -> Vec<String> {
        let found = self.number.find_iter(title);
        sorted(found.map(|m| m.as_str().to_owned()).collect())
    }

    /// The volumes that an album title names: "Vol. II" is "Volume Two" is "2".
    pub fn volumes(&self, title: &str) -> Vec<String> {
        let plain: String = without_marks(title).chars().map(lower).collect();
        let found = self.volume.captures_iter(&plain).map(|c| {
            let word = &c[2];
            let nth = |words: &[&str]| words.iter().position(|w| *w == word);
            match nth(&ORDINALS).or_else(|| nth(&ROMAN)) {
                Some(n) => (n + 1).to_string(),
                None => word.trim_start_matches('0').to_owned(),
            }
        });
        sorted(found.collect())
    }

    /// Which kinds of version an album title names, one bit each.
    pub fn versions(&self, title: &str) -> u8 {
        let lowered: String = title.chars().map(lower).collect();
        let hit =
            |bits, (n, words): (usize, &Regex)| bits | (u8::from(words.is_match(&lowered)) << n);
        self.versions.iter().enumerate().fold(0, hit)
    }

    /// A catalogue number, however it is written.
    pub fn catalogue_number(&self, raw: &str) -> String {
        let bare = self.not_alnum.replace_all(raw, "").to_ascii_uppercase();
        self.zeros.replace_all(&bare, "$1$2").into_owned()
    }

    /// The first 13 digits of a barcode without its leading zeros.
    pub fn barcode(&self, raw: &str) -> Option<u64> {
        let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
        let digits = digits.trim_start_matches('0');
        if !(7..=14).contains(&digits.len()) || !self.barcode.is_match(raw) {
            return None;
        }
        digits[..digits.len().min(13)].parse().ok()
    }
}

fn sorted(mut words: Vec<String>) -> Vec<String> {
    words.sort_unstable();
    words.dedup();
    words
}

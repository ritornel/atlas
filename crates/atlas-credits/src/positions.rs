//! HUB-SPEC.md §13.4 Discogs track-position reader.

use crate::normalise::{casefold, is_py_isalpha, is_py_isdigit, is_py_whitespace};

/// §13.4 position normalisation:
/// 1. Full Unicode casefold with all §4 whitespace removed.
/// 2. `.` or `-` flanked on both sides by Unicode `isdigit` becomes `-`.
/// 3. In each run of ASCII digits, leading zeros are dropped except the last digit.
pub fn normalise_position(text: &str) -> String {
    let folded = casefold(text);
    let chars: Vec<char> = folded.chars().filter(|&c| !is_py_whitespace(c)).collect();
    let mut sep_norm = String::with_capacity(folded.len());
    for (i, &c) in chars.iter().enumerate() {
        if (c == '.' || c == '-')
            && i > 0
            && i + 1 < chars.len()
            && is_py_isdigit(chars[i - 1])
            && is_py_isdigit(chars[i + 1])
        {
            sep_norm.push('-');
        } else {
            sep_norm.push(c);
        }
    }
    strip_ascii_leading_zeros(&sep_norm)
}

fn strip_ascii_leading_zeros(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let mut keep = start;
            while keep + 1 < i && bytes[keep] == b'0' {
                keep += 1;
            }
            out.push_str(&text[keep..i]);
        } else {
            let Some(ch) = text[i..].chars().next() else {
                break;
            };
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// §13.4 line matching against an edition's normalised track positions.
pub fn family(wanted: &str, positions: &[String]) -> Vec<usize> {
    let exact: Vec<usize> = positions
        .iter()
        .enumerate()
        .filter_map(|(i, p)| (p == wanted).then_some(i))
        .collect();
    if !exact.is_empty() {
        return exact;
    }
    if let Some(side_ch) = parse_side_letter(wanted) {
        return positions
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                let mut chars = p.chars();
                let first = chars.next()?;
                let second = chars.next()?;
                (first == side_ch && is_py_isdigit(second)).then_some(i)
            })
            .collect();
    }
    if wanted.chars().next_back().is_some_and(is_py_isdigit) {
        return positions
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                let rest = p.strip_prefix(wanted)?;
                let next = rest.chars().next()?;
                (next == '-' || is_py_isalpha(next)).then_some(i)
            })
            .collect();
    }
    Vec::new()
}

fn parse_side_letter(wanted: &str) -> Option<char> {
    let tail = wanted.strip_prefix("side").unwrap_or(wanted);
    let mut chars = tail.chars();
    let ch = chars.next()?;
    if chars.next().is_none() && ch.is_ascii_lowercase() {
        Some(ch)
    } else {
        None
    }
}

/// Split `piece` at every ASCII case-insensitive `to` flanked on both sides by
/// one or more §4 whitespace characters (`\s+to\s+`).
pub fn split_on_to(piece: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut seg_start = 0;
    let mut i = 0;
    while i < piece.len() {
        let Some(ch) = piece[i..].chars().next() else {
            break;
        };
        if !is_py_whitespace(ch) {
            i += ch.len_utf8();
            continue;
        }
        let mut j = i + ch.len_utf8();
        while let Some(next) = piece[j..].chars().next() {
            if is_py_whitespace(next) {
                j += next.len_utf8();
            } else {
                break;
            }
        }
        let after_ws = piece.as_bytes().get(j..j + 2);
        let is_to = matches!(after_ws, Some([b't' | b'T', b'o' | b'O']));
        if is_to {
            let k = j + 2;
            if let Some(after_to) = piece[k..].chars().next()
                && is_py_whitespace(after_to)
            {
                let mut end = k + after_to.len_utf8();
                while let Some(next) = piece[end..].chars().next() {
                    if is_py_whitespace(next) {
                        end += next.len_utf8();
                    } else {
                        break;
                    }
                }
                out.push(&piece[seg_start..i]);
                seg_start = end;
                i = end;
                continue;
            }
        }
        i = j;
    }
    out.push(&piece[seg_start..]);
    out
}

/// §13.4 resolve a credit's `track_pos` against raw track position strings.
/// Returns `None` if no element can be read (credit stays album-wide).
pub fn resolve_track_pos(track_pos: &str, track_positions: &[String]) -> Option<Vec<usize>> {
    let norm_positions: Vec<String> = track_positions
        .iter()
        .map(|p| normalise_position(p))
        .collect();
    resolve_track_pos_precomputed(track_pos, &norm_positions)
}

/// Resolve `track_pos` against pre-normalised edition track positions.
pub(crate) fn resolve_track_pos_precomputed(
    track_pos: &str,
    norm_positions: &[String],
) -> Option<Vec<usize>> {
    let mut out = Vec::new();
    for raw_piece in track_pos.split(',') {
        let piece = raw_piece.trim_matches(is_py_whitespace);
        if piece.is_empty() {
            continue;
        }
        if let Some(digits) = piece.strip_prefix('#')
            && !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit())
        {
            if let Ok(line_no) = digits.parse::<usize>()
                && line_no >= 1
                && line_no <= norm_positions.len()
            {
                out.push(line_no - 1);
            }
            continue;
        }
        let ends: Vec<String> = split_on_to(piece)
            .into_iter()
            .map(normalise_position)
            .collect();
        match ends.as_slice() {
            [only] => {
                let mut found = family(only, norm_positions);
                if found.is_empty() && only.contains('-') {
                    for (cut, _) in only.match_indices('-') {
                        let a = family(&only[..cut], norm_positions);
                        let b = family(&only[cut + 1..], norm_positions);
                        if !a.is_empty() && !b.is_empty() {
                            let lo = a[0].min(b[0]);
                            let hi = a[a.len() - 1].max(b[b.len() - 1]);
                            found.extend(lo..=hi);
                            break;
                        }
                    }
                }
                out.extend(found);
            }
            [left, right] => {
                let a = family(left, norm_positions);
                let b = family(right, norm_positions);
                if !a.is_empty() && !b.is_empty() {
                    let lo = a[0].min(b[0]);
                    let hi = a[a.len() - 1].max(b[b.len() - 1]);
                    out.extend(lo..=hi);
                }
            }
            _ => {}
        }
    }
    if out.is_empty() {
        None
    } else {
        out.sort_unstable();
        out.dedup();
        Some(out)
    }
}

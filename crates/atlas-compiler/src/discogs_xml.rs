//! Streaming Discogs XML dump parsers for `discogs_*_releases.xml.gz` and
//! `discogs_*_artists.xml.gz` (EOF-drained `MultiGzDecoder`).
//!
//! Mirrors the exact track (`<sub_tracks>` pre-order flattening, 1-based `seq`,
//! `#<seq>` fallback `track_pos`), credit (`<extraartists>` release + track,
//! `<anv>` -> `credited_as`), duration, and year conventions of the metadata
//! mirror loader so `atlas-credits` builds byte-identical `DiscogsPart` records
//! directly from the monthly Discogs XML dumps.

use std::collections::HashMap;
use std::io::BufRead;
use std::path::Path;

use atlas_credits::{DiscogsCreditRow, DiscogsReleaseRow, DiscogsTrackRow, is_canonical_decimal};
use quick_xml::escape::{resolve_xml_entity, unescape};
use quick_xml::events::{BytesStart, Event};
use quick_xml::reader::Reader;

use crate::error::CompilerError;
use crate::helpers::{
    drain_to_eof, open_gz_file, role_text_has_classed_credit, strip_discogs_disambig,
};

/// One flattened track line from a Discogs `<release><tracklist>` (including
/// headings with empty `position` and pre-order `<sub_tracks>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDiscogsTrack {
    pub seq: u32,
    pub position: String,
    pub title: String,
    pub duration_ms: Option<u32>,
}

/// One credit row from a Discogs release's release-level or track-level
/// `<extraartists>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDiscogsCredit {
    pub track_pos: String,
    pub artist_id: Option<u32>,
    pub artist_name: String,
    pub credited_as: String,
    pub role: String,
}

/// One studio company (`Recorded At`, `Mixed At`, `Mastered At`) from `<companies>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDiscogsStudio {
    pub kind: String,
    pub name: String,
    pub company_id: u32,
}

/// Parsed Discogs `<release>` record streamed from `discogs_*_releases.xml.gz`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ParsedDiscogsRelease {
    pub release_id: u32,
    pub master_id: Option<u32>,
    pub title: String,
    pub year: Option<i32>,
    pub genres: Vec<String>,
    pub styles: Vec<String>,
    pub artist_ids: Vec<u32>,
    pub artist_names: Vec<String>,
    pub artist_joins: Vec<String>,
    pub barcodes: Vec<String>,
    pub tracks: Vec<ParsedDiscogsTrack>,
    pub credits: Vec<ParsedDiscogsCredit>,
    pub studios: Vec<ParsedDiscogsStudio>,
}

impl ParsedDiscogsRelease {
    /// Count of track lines with a non-empty `<position>` (excludes headings).
    pub fn track_count(&self) -> u32 {
        self.tracks
            .iter()
            .filter(|t| !t.position.is_empty())
            .count() as u32
    }

    /// Returns `true` if at least one credit classifies into a role class.
    pub fn has_classed_credit(&self) -> bool {
        self.credits
            .iter()
            .any(|c| role_text_has_classed_credit(&c.role))
    }

    /// Join primary artist names as printed (stripping Discogs `" (N)"` suffixes).
    pub fn formatted_artist_name(&self) -> String {
        let mut out = String::new();
        for (idx, raw_name) in self.artist_names.iter().enumerate() {
            let clean = strip_discogs_disambig(raw_name);
            out.push_str(clean);
            if idx + 1 < self.artist_names.len() {
                let join = self
                    .artist_joins
                    .get(idx)
                    .map(String::as_str)
                    .unwrap_or("")
                    .trim();
                if join.is_empty() {
                    out.push(' ');
                } else {
                    out.push(' ');
                    out.push_str(join);
                    out.push(' ');
                }
            }
        }
        out
    }

    /// Convert into `atlas-credits` §13.1 release, track, and credit rows.
    pub fn to_credit_rows(
        &self,
    ) -> (
        DiscogsReleaseRow,
        Vec<DiscogsTrackRow>,
        Vec<DiscogsCreditRow>,
    ) {
        let rel_id_s = self.release_id.to_string();
        let master_id_s = self.master_id.map_or_else(String::new, |m| m.to_string());
        let artist_ids_s = self
            .artist_ids
            .iter()
            .copied()
            .filter(|&id| id > 0)
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join("|");

        let rel_row = DiscogsReleaseRow {
            id: rel_id_s.clone(),
            master_id: master_id_s,
            artist_ids: artist_ids_s,
        };

        let track_rows = self
            .tracks
            .iter()
            .map(|t| DiscogsTrackRow {
                release_id: rel_id_s.clone(),
                seq: t.seq.to_string(),
                position: t.position.clone(),
                title: t.title.clone(),
            })
            .collect();

        let credit_rows = self
            .credits
            .iter()
            .map(|c| DiscogsCreditRow {
                release_id: rel_id_s.clone(),
                track_pos: c.track_pos.clone(),
                artist_id: c.artist_id.map_or_else(String::new, |id| id.to_string()),
                artist_name: c.artist_name.clone(),
                role: c.role.clone(),
                credited_as: c.credited_as.clone(),
            })
            .collect();

        (rel_row, track_rows, credit_rows)
    }
}

/// Parsed Discogs `<artist>` record streamed from `discogs_*_artists.xml.gz`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ParsedDiscogsArtist {
    pub id: u32,
    pub members: Vec<u32>,
    pub groups: Vec<u32>,
    pub aliases: Vec<u32>,
    pub name_variations: Vec<String>,
}

/// Parse a Discogs track duration (`"M:SS"` or `"H:MM:SS"`, `1..=86_400` s) into ms.
pub fn parse_discogs_duration_ms(text: &str) -> Option<u32> {
    let parts: Vec<&str> = text.trim().split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    let mut seconds: u32 = 0;
    for (idx, part) in parts.iter().enumerate() {
        if part.is_empty() || part.len() > 3 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let val: u32 = part.parse().ok()?;
        if idx > 0 && (val > 59 || part.len() != 2) {
            return None;
        }
        seconds = seconds.checked_mul(60)?.checked_add(val)?;
    }
    if (1..=86_400).contains(&seconds) {
        seconds.checked_mul(1_000)
    } else {
        None
    }
}

/// Parse a Discogs 4-digit year prefix (`1860..=2100`) from `<released>`.
pub fn parse_discogs_year_str(text: &str) -> Option<i32> {
    let trimmed = text.trim();
    let prefix = trimmed.get(..4)?;
    if !prefix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let year: i32 = prefix.parse().ok()?;
    (1860..=2100).contains(&year).then_some(year)
}

/// Map Discogs `<company><entity_type_name>` to a studio kind label.
pub fn map_discogs_studio_kind(entity_type_name: &str) -> Option<&'static str> {
    match entity_type_name.trim() {
        "Recorded At" => Some("recorded_at"),
        "Mixed At" => Some("mixed_at"),
        "Mastered At" => Some("mastered_at"),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RelTag {
    Anv,
    Artist,
    Artists,
    Companies,
    Company,
    Duration,
    EntityTypeName,
    ExtraArtists,
    Genre,
    Genres,
    Id,
    Identifier,
    Identifiers,
    Join,
    MasterId,
    Name,
    Position,
    Released,
    Role,
    Style,
    Styles,
    SubTracks,
    Title,
    Track,
    Tracklist,
    Tracks,
}

impl RelTag {
    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "anv" => Self::Anv,
            "artist" => Self::Artist,
            "artists" => Self::Artists,
            "companies" => Self::Companies,
            "company" => Self::Company,
            "duration" => Self::Duration,
            "entity_type_name" => Self::EntityTypeName,
            "extraartists" => Self::ExtraArtists,
            "genre" => Self::Genre,
            "genres" => Self::Genres,
            "id" => Self::Id,
            "identifier" => Self::Identifier,
            "identifiers" => Self::Identifiers,
            "join" => Self::Join,
            "master_id" => Self::MasterId,
            "name" => Self::Name,
            "position" => Self::Position,
            "released" => Self::Released,
            "role" => Self::Role,
            "style" => Self::Style,
            "styles" => Self::Styles,
            "sub_tracks" => Self::SubTracks,
            "title" => Self::Title,
            "track" => Self::Track,
            "tracklist" => Self::Tracklist,
            "tracks" => Self::Tracks,
            _ => return None,
        })
    }
}

#[derive(Default)]
struct RawPerson {
    id: Option<u32>,
    name: Option<String>,
    anv: Option<String>,
    join: Option<String>,
    role: Option<String>,
    tracks: Option<String>,
}

impl RawPerson {
    fn set(
        &mut self,
        tag: RelTag,
        text: Option<String>,
        path_label: &str,
    ) -> Result<(), CompilerError> {
        match tag {
            RelTag::Id => {
                self.id = match text.as_deref() {
                    Some(raw) => parse_canonical_opt_id(raw, "artist <id>", path_label)?,
                    None => None,
                };
            }
            RelTag::Name => self.name = text,
            RelTag::Anv => self.anv = text,
            RelTag::Join => self.join = text,
            RelTag::Role => self.role = text,
            RelTag::Tracks => self.tracks = text,
            _ => {}
        }
        Ok(())
    }
}

#[derive(Default)]
struct RawTrack {
    position: Option<String>,
    title: Option<String>,
    duration: Option<String>,
    credits: Vec<RawPerson>,
}

#[derive(Default)]
struct RawCompany {
    id: u32,
    name: Option<String>,
    entity_type_name: Option<String>,
}

#[derive(Default)]
struct OpenRelease {
    release_id: u32,
    master_id: Option<u32>,
    title: Option<String>,
    released: Option<String>,
    genres: Vec<String>,
    styles: Vec<String>,
    artists: Vec<RawPerson>,
    credits: Vec<RawPerson>,
    tracks: Vec<RawTrack>,
    barcodes: Vec<String>,
    companies: Vec<RawCompany>,
    path: Vec<RelTag>,
    track_stack: Vec<usize>,
    text: String,
}

impl OpenRelease {
    fn new(start: &BytesStart<'_>, path_label: &str) -> Result<Self, CompilerError> {
        let raw_id =
            xml_attr_opt_raw(start, "id", path_label)?.ok_or_else(|| CompilerError::Xml {
                path: path_label.to_owned(),
                message: "missing required id attribute on <release>".into(),
            })?;
        let release_id = parse_canonical_pos_u32(&raw_id, "release id", path_label)?;
        Ok(Self {
            release_id,
            ..Self::default()
        })
    }

    fn start(
        &mut self,
        tag: RelTag,
        start: &BytesStart<'_>,
        path_label: &str,
    ) -> Result<(), CompilerError> {
        self.text.clear();
        self.path.push(tag);
        match self.path.as_slice() {
            [RelTag::Artists, RelTag::Artist] => self.artists.push(RawPerson::default()),
            [RelTag::ExtraArtists, RelTag::Artist] => self.credits.push(RawPerson::default()),
            [RelTag::Companies, RelTag::Company] => self.companies.push(RawCompany::default()),
            [RelTag::Identifiers, RelTag::Identifier] => {
                let kind = xml_attr_opt_trimmed(start, "type", path_label)?;
                let val = xml_attr_opt_trimmed(start, "value", path_label)?;
                if kind.as_deref() == Some("Barcode")
                    && let Some(v) = val
                {
                    self.barcodes.push(v);
                }
            }
            [.., RelTag::Tracklist | RelTag::SubTracks, RelTag::Track] => {
                self.track_stack.push(self.tracks.len());
                self.tracks.push(RawTrack::default());
            }
            [.., RelTag::Track, RelTag::ExtraArtists, RelTag::Artist] => {
                if let Some(tr) = self.current_track_mut() {
                    tr.credits.push(RawPerson::default());
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn end(&mut self, path_label: &str) -> Result<(), CompilerError> {
        let text = non_empty_trimmed(&self.text);
        self.text.clear();
        match self.path.as_slice() {
            [RelTag::Title] => self.title = text,
            [RelTag::MasterId] => {
                self.master_id = match text.as_deref() {
                    Some(raw) => parse_canonical_opt_id(raw, "release <master_id>", path_label)?,
                    None => None,
                };
            }
            [RelTag::Released] => self.released = text,
            [RelTag::Genres, RelTag::Genre] => {
                if let Some(g) = text {
                    self.genres.push(g);
                }
            }
            [RelTag::Styles, RelTag::Style] => {
                if let Some(s) = text {
                    self.styles.push(s);
                }
            }
            [RelTag::Artists, RelTag::Artist, field] => {
                let field = *field;
                if let Some(p) = self.artists.last_mut() {
                    p.set(field, text, path_label)?;
                }
            }
            [RelTag::ExtraArtists, RelTag::Artist, field] => {
                let field = *field;
                if let Some(p) = self.credits.last_mut() {
                    p.set(field, text, path_label)?;
                }
            }
            [RelTag::Companies, RelTag::Company, field] => {
                let field = *field;
                if let Some(co) = self.companies.last_mut() {
                    match field {
                        RelTag::Id => {
                            co.id = match text.as_deref() {
                                Some(raw) => {
                                    parse_canonical_opt_id(raw, "company <id>", path_label)?
                                        .unwrap_or(0)
                                }
                                None => 0,
                            };
                        }
                        RelTag::Name => co.name = text,
                        RelTag::EntityTypeName => co.entity_type_name = text,
                        _ => {}
                    }
                }
            }
            [.., RelTag::Track, RelTag::Position] => {
                if let Some(tr) = self.current_track_mut() {
                    tr.position = text;
                }
            }
            [.., RelTag::Track, RelTag::Title] => {
                if let Some(tr) = self.current_track_mut() {
                    tr.title = text;
                }
            }
            [.., RelTag::Track, RelTag::Duration] => {
                if let Some(tr) = self.current_track_mut() {
                    tr.duration = text;
                }
            }
            [
                ..,
                RelTag::Track,
                RelTag::ExtraArtists,
                RelTag::Artist,
                field,
            ] => {
                let field = *field;
                if let Some(tr) = self.current_track_mut()
                    && let Some(p) = tr.credits.last_mut()
                {
                    p.set(field, text, path_label)?;
                }
            }
            [.., RelTag::Tracklist | RelTag::SubTracks, RelTag::Track] => {
                self.track_stack.pop();
            }
            _ => {}
        }
        self.path.pop();
        Ok(())
    }

    fn current_track_mut(&mut self) -> Option<&mut RawTrack> {
        let idx = *self.track_stack.last()?;
        self.tracks.get_mut(idx)
    }

    fn into_parsed(self) -> ParsedDiscogsRelease {
        let year = self.released.as_deref().and_then(parse_discogs_year_str);

        let mut artist_ids = Vec::with_capacity(self.artists.len());
        let mut artist_names = Vec::with_capacity(self.artists.len());
        let mut artist_joins = Vec::with_capacity(self.artists.len());
        for a in self.artists {
            artist_ids.push(a.id.unwrap_or(0));
            artist_names.push(a.name.unwrap_or_default());
            artist_joins.push(a.join.unwrap_or_default());
        }

        let mut credits = Vec::with_capacity(self.credits.len());
        for p in self.credits {
            credits.push(ParsedDiscogsCredit {
                track_pos: p.tracks.unwrap_or_default(),
                artist_id: p.id,
                artist_name: p.name.unwrap_or_default(),
                credited_as: p.anv.unwrap_or_default(),
                role: p.role.unwrap_or_default(),
            });
        }

        let mut tracks = Vec::with_capacity(self.tracks.len());
        for (idx, tr) in self.tracks.into_iter().enumerate() {
            let seq = (idx + 1) as u32;
            let pos = tr.position.unwrap_or_default();
            let track_place = if !pos.is_empty() {
                pos.clone()
            } else {
                format!("#{seq}")
            };
            let duration_ms = tr.duration.as_deref().and_then(parse_discogs_duration_ms);
            tracks.push(ParsedDiscogsTrack {
                seq,
                position: pos,
                title: tr.title.unwrap_or_default(),
                duration_ms,
            });
            for p in tr.credits {
                credits.push(ParsedDiscogsCredit {
                    track_pos: track_place.clone(),
                    artist_id: p.id,
                    artist_name: p.name.unwrap_or_default(),
                    credited_as: p.anv.unwrap_or_default(),
                    role: p.role.unwrap_or_default(),
                });
            }
        }

        let mut studios = Vec::new();
        for co in self.companies {
            if let (Some(name), Some(kind_raw)) = (co.name, co.entity_type_name)
                && let Some(kind) = map_discogs_studio_kind(&kind_raw)
            {
                studios.push(ParsedDiscogsStudio {
                    kind: kind.to_owned(),
                    name,
                    company_id: co.id,
                });
            }
        }

        ParsedDiscogsRelease {
            release_id: self.release_id,
            master_id: self.master_id,
            title: self.title.unwrap_or_default(),
            year,
            genres: self.genres,
            styles: self.styles,
            artist_ids,
            artist_names,
            artist_joins,
            barcodes: self.barcodes,
            tracks,
            credits,
            studios,
        }
    }
}

/// Stream every `<release>` from `discogs_*_releases.xml.gz`, verifying full
/// EOF-drained gzip integrity after `</releases>`.
pub fn stream_discogs_releases_xml<F>(
    xml_gz_path: &Path,
    mut on_release: F,
) -> Result<u64, CompilerError>
where
    F: FnMut(ParsedDiscogsRelease) -> Result<(), CompilerError>,
{
    let path_str = xml_gz_path.display().to_string();
    let gz = open_gz_file(xml_gz_path)?;
    let (count, inner) = stream_discogs_releases_xml_reader(gz, &path_str, |rel| {
        on_release(rel)?;
        Ok(true)
    })?;
    drain_to_eof(inner, xml_gz_path)?;
    Ok(count)
}

/// Stream `<release>` records from `discogs_*_releases.xml.gz` until `on_release`
/// returns `Ok(false)` (used for bounded local spot-checks without reading 11 GB).
pub fn stream_discogs_releases_xml_until<F>(
    xml_gz_path: &Path,
    on_release: F,
) -> Result<u64, CompilerError>
where
    F: FnMut(ParsedDiscogsRelease) -> Result<bool, CompilerError>,
{
    let path_str = xml_gz_path.display().to_string();
    let gz = open_gz_file(xml_gz_path)?;
    let (count, _) = stream_discogs_releases_xml_reader(gz, &path_str, on_release)?;
    Ok(count)
}

/// Stream `<release>` records from any `BufRead` XML source, returning
/// `(count, inner_reader)`.
pub fn stream_discogs_releases_xml_reader<R, F>(
    input: R,
    path_label: &str,
    mut on_release: F,
) -> Result<(u64, R), CompilerError>
where
    R: BufRead,
    F: FnMut(ParsedDiscogsRelease) -> Result<bool, CompilerError>,
{
    let mut reader = Reader::from_reader(input);
    let mut xml_buf = Vec::with_capacity(8192);
    let mut skip_buf = Vec::with_capacity(4096);
    let mut in_root = false;
    let mut open: Option<OpenRelease> = None;
    let mut seen_release_ids = CompactU32Set::default();
    let mut count = 0u64;

    loop {
        xml_buf.clear();
        let ev = reader
            .read_event_into(&mut xml_buf)
            .map_err(|e| CompilerError::Xml {
                path: path_label.to_owned(),
                message: e.to_string(),
            })?;
        match (ev, &mut open) {
            (Event::Start(ref s), None) if !in_root => {
                if s.name().as_ref() != "releases" {
                    return Err(CompilerError::Xml {
                        path: path_label.to_owned(),
                        message: format!("expected <releases>, found <{}>", s.name().as_ref()),
                    });
                }
                in_root = true;
            }
            (Event::Start(ref s), None) => {
                if s.name().as_ref() == "release" {
                    open = Some(OpenRelease::new(s, path_label)?);
                } else {
                    skip_xml_elem(&mut reader, s, &mut skip_buf, path_label)?;
                }
            }
            (Event::Empty(ref s), None) if in_root && s.name().as_ref() == "release" => {
                let done = OpenRelease::new(s, path_label)?;
                if !seen_release_ids.insert(done.release_id) {
                    return Err(CompilerError::Xml {
                        path: path_label.to_owned(),
                        message: format!("duplicate Discogs release id {}", done.release_id),
                    });
                }
                count += 1;
                if !on_release(done.into_parsed())? {
                    break;
                }
            }
            (Event::Start(ref s), Some(cur)) => match RelTag::from_name(s.name().as_ref()) {
                Some(tag) => cur.start(tag, s, path_label)?,
                None => skip_xml_elem(&mut reader, s, &mut skip_buf, path_label)?,
            },
            (Event::Empty(ref s), Some(cur)) => {
                if let Some(tag) = RelTag::from_name(s.name().as_ref()) {
                    cur.start(tag, s, path_label)?;
                    cur.end(path_label)?;
                }
            }
            (Event::Text(t), Some(cur)) => cur.text.push_str(t.as_ref()),
            (Event::CData(t), Some(cur)) => cur.text.push_str(t.as_ref()),
            (Event::GeneralRef(e), Some(cur)) => {
                if let Ok(Some(c)) = e.resolve_char_ref() {
                    if c != '\0' {
                        cur.text.push(c);
                    }
                } else if let Some(resolved) = resolve_xml_entity(e.as_ref()) {
                    cur.text.push_str(resolved);
                }
            }
            (Event::End(_), Some(cur)) if cur.path.is_empty() => {
                if let Some(done) = open.take() {
                    if !seen_release_ids.insert(done.release_id) {
                        return Err(CompilerError::Xml {
                            path: path_label.to_owned(),
                            message: format!("duplicate Discogs release id {}", done.release_id),
                        });
                    }
                    count += 1;
                    let keep_going = on_release(done.into_parsed())?;
                    if !keep_going {
                        break;
                    }
                }
            }
            (Event::End(_), Some(cur)) => cur.end(path_label)?,
            (Event::End(ref e), None) if in_root && e.name().as_ref() == "releases" => break,
            (Event::Eof, _) => {
                return Err(CompilerError::Xml {
                    path: path_label.to_owned(),
                    message: "unexpected EOF before </releases>".into(),
                });
            }
            _ => {}
        }
    }

    Ok((count, reader.into_inner()))
}

/// Stream every `<artist>` from `discogs_*_artists.xml.gz`, extracting
/// `members`, `groups`, `aliases` (IDs only) AND `<namevariations><name>` text,
/// verifying full EOF-drained gzip integrity after `</artists>`.
pub fn stream_discogs_artists_xml<F>(xml_gz_path: &Path, on_artist: F) -> Result<u64, CompilerError>
where
    F: FnMut(ParsedDiscogsArtist) -> Result<(), CompilerError>,
{
    let path_str = xml_gz_path.display().to_string();
    let gz = open_gz_file(xml_gz_path)?;
    let (count, inner) = stream_discogs_artists_xml_reader(gz, &path_str, on_artist)?;
    drain_to_eof(inner, xml_gz_path)?;
    Ok(count)
}

/// Stream `<artist>` records from any `BufRead` XML source, returning
/// `(count, inner_reader)`.
pub fn stream_discogs_artists_xml_reader<R, F>(
    input: R,
    path_label: &str,
    mut on_artist: F,
) -> Result<(u64, R), CompilerError>
where
    R: BufRead,
    F: FnMut(ParsedDiscogsArtist) -> Result<(), CompilerError>,
{
    let mut reader = Reader::from_reader(input);
    let mut xml_buf = Vec::with_capacity(4096);
    let mut skip_buf = Vec::with_capacity(4096);

    let mut in_root = false;
    let mut in_artist = false;
    let mut in_id = false;
    let mut section: u8 = 0; // 1=members, 2=groups, 3=aliases, 4=namevariations
    let mut in_nv_name = false;
    let mut artist = ParsedDiscogsArtist::default();
    let mut text = String::with_capacity(128);
    let mut count = 0u64;

    loop {
        xml_buf.clear();
        let ev = reader
            .read_event_into(&mut xml_buf)
            .map_err(|e| CompilerError::Xml {
                path: path_label.to_owned(),
                message: e.to_string(),
            })?;
        match ev {
            Event::Start(ref s) if !in_root => {
                if s.name().as_ref() != "artists" {
                    return Err(CompilerError::Xml {
                        path: path_label.to_owned(),
                        message: format!("expected <artists>, found <{}>", s.name().as_ref()),
                    });
                }
                in_root = true;
            }
            Event::Start(ref s) if !in_artist => {
                if s.name().as_ref() == "artist" {
                    in_artist = true;
                    in_id = false;
                    section = 0;
                    in_nv_name = false;
                    artist = ParsedDiscogsArtist::default();
                } else {
                    skip_xml_elem(&mut reader, s, &mut skip_buf, path_label)?;
                }
            }
            Event::Start(ref s) if in_artist => {
                let name = s.name();
                let n = name.as_ref();
                if section == 0 {
                    match n {
                        "id" => {
                            in_id = true;
                            text.clear();
                        }
                        "members" => section = 1,
                        "groups" => section = 2,
                        "aliases" => section = 3,
                        "namevariations" => section = 4,
                        _ => skip_xml_elem(&mut reader, s, &mut skip_buf, path_label)?,
                    }
                } else if section == 4 && n == "name" {
                    in_nv_name = true;
                    text.clear();
                } else if n == "name" {
                    if let Some(raw_id) = xml_attr_opt_raw(s, "id", path_label)? {
                        let ref_id =
                            parse_canonical_pos_u32(&raw_id, "artist graph <name id>", path_label)?;
                        match section {
                            1 => artist.members.push(ref_id),
                            2 => artist.groups.push(ref_id),
                            3 => artist.aliases.push(ref_id),
                            _ => {}
                        }
                    }
                    skip_xml_elem(&mut reader, s, &mut skip_buf, path_label)?;
                } else {
                    skip_xml_elem(&mut reader, s, &mut skip_buf, path_label)?;
                }
            }
            Event::Empty(ref s) if in_artist && section != 0 && s.name().as_ref() == "name" => {
                if section != 4
                    && let Some(raw_id) = xml_attr_opt_raw(s, "id", path_label)?
                {
                    let ref_id =
                        parse_canonical_pos_u32(&raw_id, "artist graph <name id>", path_label)?;
                    match section {
                        1 => artist.members.push(ref_id),
                        2 => artist.groups.push(ref_id),
                        3 => artist.aliases.push(ref_id),
                        _ => {}
                    }
                }
            }
            Event::Text(t) if in_id || in_nv_name => {
                text.push_str(t.as_ref());
            }
            Event::CData(t) if in_id || in_nv_name => {
                text.push_str(t.as_ref());
            }
            Event::GeneralRef(e) if in_id || in_nv_name => {
                if let Ok(Some(c)) = e.resolve_char_ref() {
                    if c != '\0' {
                        text.push(c);
                    }
                } else if let Some(resolved) = resolve_xml_entity(e.as_ref()) {
                    text.push_str(resolved);
                }
            }
            Event::End(ref e) if in_artist => {
                let name = e.name();
                let n = name.as_ref();
                if in_id && n == "id" {
                    artist.id = parse_canonical_pos_u32(&text, "artist <id>", path_label)?;
                    in_id = false;
                    text.clear();
                } else if in_nv_name && n == "name" {
                    if let Some(nv) = non_empty_trimmed(&text) {
                        artist.name_variations.push(nv);
                    }
                    in_nv_name = false;
                    text.clear();
                } else if (section == 1 && n == "members")
                    || (section == 2 && n == "groups")
                    || (section == 3 && n == "aliases")
                    || (section == 4 && n == "namevariations")
                {
                    section = 0;
                } else if n == "artist" {
                    in_artist = false;
                    if artist.id == 0 {
                        return Err(CompilerError::Xml {
                            path: path_label.to_owned(),
                            message: "missing required <id> element in <artist>".into(),
                        });
                    }
                    count += 1;
                    on_artist(std::mem::take(&mut artist))?;
                }
            }
            Event::End(ref e) if in_root && e.name().as_ref() == "artists" => break,
            Event::Eof => {
                return Err(CompilerError::Xml {
                    path: path_label.to_owned(),
                    message: "unexpected EOF before </artists>".into(),
                });
            }
            _ => {}
        }
    }

    Ok((count, reader.into_inner()))
}

/// Compact paged bitset for duplicate `u32` ID detection (~4 MiB for 35M dense
/// Discogs release IDs, 512 B for sparse synthetic test IDs).
#[derive(Default)]
struct CompactU32Set {
    pages: HashMap<u32, Box<[u64; 64]>>,
}

impl CompactU32Set {
    fn insert(&mut self, id: u32) -> bool {
        let page_key = id >> 12;
        let offset = (id & 0x0FFF) as usize;
        let word_idx = offset >> 6;
        let bit = 1u64 << (offset & 63);
        let page = self
            .pages
            .entry(page_key)
            .or_insert_with(|| Box::new([0u64; 64]));
        if (page[word_idx] & bit) != 0 {
            false
        } else {
            page[word_idx] |= bit;
            true
        }
    }
}

fn xml_attr_opt_raw(
    start: &BytesStart<'_>,
    name: &str,
    path_label: &str,
) -> Result<Option<String>, CompilerError> {
    let attr = start
        .try_get_attribute(name)
        .map_err(|e| CompilerError::Xml {
            path: path_label.to_owned(),
            message: format!("malformed XML attribute '{name}': {e}"),
        })?;
    let Some(a) = attr else {
        return Ok(None);
    };
    let decoded = unescape(&a.value).map_err(|e| CompilerError::Xml {
        path: path_label.to_owned(),
        message: format!("invalid escape in XML attribute '{name}': {e}"),
    })?;
    Ok(Some(decoded.into_owned()))
}

fn xml_attr_opt_trimmed(
    start: &BytesStart<'_>,
    name: &str,
    path_label: &str,
) -> Result<Option<String>, CompilerError> {
    Ok(xml_attr_opt_raw(start, name, path_label)?
        .as_deref()
        .and_then(non_empty_trimmed))
}

fn non_empty_trimmed(s: &str) -> Option<String> {
    let trimmed = s.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn parse_canonical_pos_u32(raw: &str, field: &str, path_label: &str) -> Result<u32, CompilerError> {
    let trimmed = raw.trim();
    if !is_canonical_decimal(trimmed) {
        return Err(CompilerError::Xml {
            path: path_label.to_owned(),
            message: format!("{field} is not a canonical decimal integer: '{trimmed}'"),
        });
    }
    let val = trimmed.parse::<u32>().map_err(|e| CompilerError::Xml {
        path: path_label.to_owned(),
        message: format!("{field} '{trimmed}' overflows u32: {e}"),
    })?;
    if val == 0 {
        return Err(CompilerError::Xml {
            path: path_label.to_owned(),
            message: format!("{field} must be > 0, got '0'"),
        });
    }
    Ok(val)
}

fn parse_canonical_opt_id(
    raw: &str,
    field: &str,
    path_label: &str,
) -> Result<Option<u32>, CompilerError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "0" {
        return Ok(None);
    }
    parse_canonical_pos_u32(trimmed, field, path_label).map(Some)
}

fn skip_xml_elem<R: BufRead>(
    reader: &mut Reader<R>,
    start: &BytesStart<'_>,
    skip_buf: &mut Vec<u8>,
    path_str: &str,
) -> Result<(), CompilerError> {
    let end = start.to_end().into_owned();
    skip_buf.clear();
    reader
        .read_to_end_into(end.name(), skip_buf)
        .map_err(|e| CompilerError::Xml {
            path: path_str.to_owned(),
            message: e.to_string(),
        })?;
    Ok(())
}

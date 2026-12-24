//! Which code-only crosswalk pairs to refuse. A shared barcode or catalogue
//! number is often two different records. Where someone has read the two
//! (`code_link_verdicts`), that decides. Otherwise the names or the track lists
//! must back the pair, and the entries that leaves in doubt are listed to read.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::hash::{DefaultHasher, Hash, Hasher};

use atlas_credits::normalise::{is_word_char, normalise_title, plain};
use atlas_format::sentinels::{DISCOGS_NO_ARTIST, DISCOGS_UNKNOWN_ARTIST, DISCOGS_VARIOUS};

use crate::builders::derived_links::MAX_TRACK_DUR_DIFF_MS;
use crate::code_link_verdicts::{LiveVerdicts, Place, Verdict};
use crate::error::CompilerError;
use crate::pg::PgClient;

/// Titles and words shorter than this (normalised, in bytes) are too common to
/// say anything.
const MIN_TITLE_BYTES: usize = 4;

/// How Discogs joins a title to its translation or transliteration.
pub const BILINGUAL: &str = " = ";

/// What backs a pair besides its code, strongest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Backing {
    /// Four in five track titles, or more than half with as many tracks.
    Tracks,
    Lengths,
    TitleAndCount,
    ArtistAndCount,
    /// Half of the track titles.
    SomeTracks,
    TitleAndTime,
    TitleAlone,
    ArtistAndTime,
    /// The release titles are the same, and nothing else agrees.
    SameTitle,
}

impl Backing {
    /// Whether links on this evidence are to be read. In samples of up to 219 of
    /// each kind, the others were wrong at most once in a hundred.
    pub fn is_weak(self, by_barcode: bool) -> bool {
        match self {
            Self::Tracks | Self::Lengths => false,
            Self::TitleAndCount | Self::ArtistAndCount => !by_barcode,
            _ => true,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Tracks => "tracks",
            Self::Lengths => "lengths",
            Self::TitleAndCount => "title and count",
            Self::ArtistAndCount => "artist and count",
            Self::SomeTracks => "some tracks",
            Self::TitleAndTime => "title and time",
            Self::TitleAlone => "title alone",
            Self::ArtistAndTime => "artist and time",
            Self::SameTitle => "same title",
        }
    }
}

/// An album and a Discogs entry (`dm:<id>` or `dr:<id>`), with the two releases to
/// read them on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Card {
    pub rg_gid: String,
    pub entry: String,
    pub mb_release: String,
    pub dc_release: u32,
    pub mb_print: String,
    pub dc_print: String,
}

impl Card {
    pub fn place(&self) -> (&str, &str) {
        (&self.rg_gid, &self.entry)
    }

    pub fn pair(&self) -> (String, u32) {
        (self.mb_release.clone(), self.dc_release)
    }

    /// Its line in `code_links_to_read.tsv`.
    pub fn line(&self, shares: &str, why: &str) -> String {
        format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{shares}\t{why}\n",
            self.rg_gid, self.entry, self.mb_release, self.dc_release, self.mb_print, self.dc_print
        )
    }
}

/// A link that only codes make and no one has read, on its best release pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadLink {
    pub card: Card,
    /// `None` if the rule refuses every pair.
    pub backing: Option<Backing>,
    pub by_barcode: bool,
    /// An album title inside the other or a shared artist, if the rule refuses.
    names_agree: bool,
    track_gap: usize,
}

/// Release pairs whose shared code nothing else backs.
#[derive(Debug, Default)]
pub struct RefusedCodeLinks {
    /// `(mb_release_group_id, entry)` -> the link, if no verdict covers it.
    pub unread: BTreeMap<(i32, String), UnreadLink>,
    /// `(mb_release_id, discogs_release_id)`
    release_pairs: BTreeSet<(i32, u32)>,
    /// Pairs that the rule keeps and a reader refuses, and their album and entry.
    read_as_refused: Vec<((i32, u32), Place)>,
    /// Pairs that the rule refuses and that stay because the album was read as "same".
    only_read_pairs: HashSet<(i32, u32)>,
    /// `(mb_release_group_id, discogs_master_id)` -> refused release pairs.
    pairs_per_master: HashMap<(i32, u32), u32>,
    /// The same for all the release pairs in question, kept or refused.
    doubtful_per_master: HashMap<(i32, u32), u32>,
    /// All the pairs in question whose Discogs release has no master, by release.
    doubtful_lone: HashMap<u32, HashSet<i32>>,
}

/// One release's tracks, reduced to what tells two releases apart.
#[derive(Debug, Default, Clone)]
pub struct TrackList {
    /// Distinct normalised titles, hashed.
    titles: HashSet<u64>,
    /// Each side of a title written as `A = B`, and the whole title it is from.
    halves: HashMap<u64, u64>,
    /// 0 where unknown.
    durs_ms: Vec<u32>,
    headings_ms: u64,
    print: Print,
}

impl TrackList {
    pub fn push(&mut self, title: &str, dur_ms: u32) {
        self.print.add(title);
        if let Some(whole) = title_key(title) {
            self.titles.insert(whole);
            if title.contains(BILINGUAL) {
                let halves = title.split(BILINGUAL).filter_map(title_key);
                self.halves.extend(halves.map(|half| (half, whole)));
            }
        }
        self.durs_ms.push(dur_ms);
    }

    /// A row that is no track, but may carry the length of those below it.
    pub fn push_heading(&mut self, dur_ms: u32) {
        self.headings_ms += u64::from(dur_ms);
    }

    /// The tracks' total, and how many of them have a length.
    fn running_time(&self) -> (u64, usize) {
        let total = self.durs_ms.iter().copied().map(u64::from).sum();
        (total, self.durs_ms.iter().filter(|&&d| d > 0).count())
    }
}

/// A fingerprint of titles in order, blind to case, accents and punctuation.
#[derive(Debug, Default, Clone, Copy)]
pub struct Print(u64);

impl Print {
    pub fn add(&mut self, title: &str) {
        let mut h = blake3::Hasher::new();
        h.update(&self.0.to_le_bytes());
        h.update(plain(title).as_bytes());
        let mut out = [0; 8];
        out.copy_from_slice(&h.finalize().as_bytes()[..8]);
        self.0 = u64::from_le_bytes(out);
    }

    /// What a verdict was read on: these track titles, and the release's.
    pub fn with(mut self, title: &str) -> String {
        self.add(title);
        format!("{:016x}", self.0)
    }
}

/// A placeholder is no title.
fn title_key(title: &str) -> Option<u64> {
    let norm = normalise_title(Some(title));
    if norm.is_empty() || norm == "untitled" {
        return None;
    }
    let mut h = DefaultHasher::new();
    norm.hash(&mut h);
    Some(h.finish())
}

/// What shows that two releases that share a code are the same album, if
/// anything does.
///
/// Half of the longer track list's titles in both settles it. If either side
/// has no track list, one title must be inside the other. Otherwise the lists
/// must be equally long with lengths that fit, or a name must agree and the
/// lists be equally long or run for the same time, since Discogs often groups
/// or splits the tracks of one recording differently.
///
/// The name is one title inside the other, or a shared artist. The artist is
/// weaker, since one artist's records often have neighbouring numbers: the
/// titles must also share a word or be in different scripts, and lists that are
/// equally long must not have nearly every length off, or be one track each
/// unless its length fits.
pub fn code_link_backing(
    mb_titles: &[&str],
    dc_titles: &[&str],
    shares_artist: bool,
    mb: &TrackList,
    dc: &TrackList,
) -> Option<Backing> {
    let count = mb.durs_ms.len();
    match tracks_overlap(mb, dc) {
        Some(share) if share >= 0.8 || (share > 0.5 && count == dc.durs_ms.len()) => {
            return Some(Backing::Tracks);
        }
        Some(_) => return Some(Backing::SomeTracks),
        None => {}
    }
    let title_agrees = titles_overlap(mb_titles, dc_titles);
    if count == 0 || dc.durs_ms.is_empty() {
        return title_agrees.then_some(Backing::TitleAlone);
    }
    let artist_agrees = shares_artist && titles_could_agree(mb_titles, dc_titles);
    if count != dc.durs_ms.len() {
        return match (title_agrees, artist_agrees) {
            (true, _) => Some(Backing::TitleAndTime),
            (_, true) => Some(Backing::ArtistAndTime),
            _ => None,
        }
        .filter(|_| running_time_fits(mb, dc));
    }
    let (known, fit) = fitting_lengths(mb, dc, 0);
    if fit > 1 && fit * 2 >= known {
        return Some(Backing::Lengths);
    }
    if title_agrees {
        return Some(Backing::TitleAndCount);
    }
    let same_tracks = if count == 1 {
        fit == 1 && running_time_fits(mb, dc)
    } else {
        // The same total allows for another master, but not for other tracks.
        let (_, near) = fitting_lengths(mb, dc, 2);
        fit * 5 >= known || (near * 5 >= known && running_time_fits(mb, dc))
    };
    (artist_agrees && same_tracks).then_some(Backing::ArtistAndCount)
}

/// The share of the longer list's titles that are in both, if at least half. A
/// Discogs title counts once, even if both its sides match.
fn tracks_overlap(mb: &TrackList, dc: &TrackList) -> Option<f64> {
    let shared: HashSet<u64> = mb
        .titles
        .iter()
        .filter_map(|t| dc.titles.get(t).or_else(|| dc.halves.get(t)))
        .copied()
        .collect();
    let share = shared.len() as f64 / mb.titles.len().max(dc.titles.len()).max(1) as f64;
    (share >= 0.5).then_some(share)
}

/// Whether the totals are within 2%. MusicBrainz must know every length.
/// Discogs may time a heading and not the tracks below it, so where some have
/// no length the headings count too. Without headings, half must have one.
fn running_time_fits(mb: &TrackList, dc: &TrackList) -> bool {
    let (mb_ms, mb_timed) = mb.running_time();
    let (dc_ms, dc_timed) = dc.running_time();
    let fits = |ms: u64| mb_ms.abs_diff(ms) <= mb_ms / 50;
    let untimed = dc.durs_ms.len() - dc_timed;
    mb_timed == mb.durs_ms.len()
        && ((untimed <= dc_timed && fits(dc_ms))
            || (untimed > 0 && dc.headings_ms > 0 && fits(dc_ms + dc.headings_ms)))
}

/// How many tracks have a length on both sides, and how many of those are
/// within 3 seconds, or within `percent` if that is more. `(0, 0)` when fewer
/// than half do, too few to judge by.
fn fitting_lengths(mb: &TrackList, dc: &TrackList, percent: u32) -> (usize, usize) {
    let (mut known, mut fit) = (0, 0);
    for (&m, &d) in mb.durs_ms.iter().zip(&dc.durs_ms) {
        if m > 0 && d > 0 {
            known += 1;
            let slack = MAX_TRACK_DUR_DIFF_MS.max(m / 100 * percent);
            fit += usize::from(m.abs_diff(d) <= slack);
        }
    }
    if known * 2 < mb.durs_ms.len() {
        return (0, 0);
    }
    (known, fit)
}

fn titles_overlap(mb: &[&str], dc: &[&str]) -> bool {
    let dc: Vec<String> = dc
        .iter()
        .flat_map(|t| t.split(BILINGUAL))
        .map(plain)
        .collect();
    mb.iter().map(|t| plain(t)).any(|m| {
        dc.iter().any(|d| {
            let (short, long) = if m.len() < d.len() { (&m, d) } else { (d, &m) };
            short.len() >= MIN_TITLE_BYTES && long.contains(short.as_str())
        })
    })
}

/// Whether the titles share a word, or cannot be compared because only one side
/// is in Latin script.
fn titles_could_agree(mb: &[&str], dc: &[&str]) -> bool {
    let words = |titles: &[&str]| -> HashSet<String> {
        titles
            .iter()
            .flat_map(|t| t.split(|c| !is_word_char(c)))
            .map(plain)
            .filter(|w| w.len() >= MIN_TITLE_BYTES)
            .collect()
    };
    is_latin(mb) != is_latin(dc) || !words(mb).is_disjoint(&words(dc))
}

fn is_latin(titles: &[&str]) -> bool {
    titles
        .iter()
        .flat_map(|t| t.chars())
        .filter(|c| c.is_alphabetic())
        .all(|c| matches!(c, '\0'..='\u{024F}' | '\u{1E00}'..='\u{1EFF}'))
}

/// The pairs in question: no URL, and not both the same release title and an
/// artist in common. Various, Unknown Artist and No Artist are no one's.
fn pairs_cte() -> String {
    format!(
        "WITH p AS MATERIALIZED ( \
           SELECT * FROM ( \
             SELECT x.mb_release_id AS rel, x.discogs_release_id AS rid, x.by_barcode, \
                    x.same_title IS TRUE AS same_title, \
                    EXISTS (SELECT 1 FROM unnest(d.artist_ids) AS dc(id) \
                            JOIN crosswalk.artist_mb_discogs a ON a.discogs_artist_id = dc.id \
                            JOIN mb.artist_credit_name acn ON acn.artist = a.mb_artist_id \
                            WHERE acn.artist_credit IN (r.artist_credit, rg.artist_credit) \
                              AND dc.id NOT IN ({DISCOGS_VARIOUS}, {DISCOGS_UNKNOWN_ARTIST}, \
                                                {DISCOGS_NO_ARTIST})) AS shares_artist \
             FROM crosswalk.release_mb_discogs x \
             JOIN mb.release r ON r.id = x.mb_release_id \
             JOIN mb.release_group rg ON rg.id = r.release_group \
             JOIN discogs.release d ON d.id = x.discogs_release_id \
             WHERE x.in_dump AND NOT x.by_url) q \
           WHERE NOT (same_title AND shares_artist))"
    )
}

impl RefusedCodeLinks {
    pub fn len(&self) -> u64 {
        self.release_pairs.len() as u64
    }

    pub fn is_empty(&self) -> bool {
        self.release_pairs.is_empty()
    }

    /// Adds the pairs that only a reader refuses, once it is known which of those
    /// refusals stand.
    pub fn add_read(&mut self, verdicts: &LiveVerdicts) {
        for (pair, (rg_id, entry)) in std::mem::take(&mut self.read_as_refused) {
            if verdicts.on(rg_id, entry) == Verdict::Refused {
                self.release_pairs.insert(pair);
            }
        }
    }

    pub fn refuses_release(&self, mb_release_id: i32, discogs_release_id: u32) -> bool {
        self.release_pairs
            .contains(&(mb_release_id, discogs_release_id))
    }

    /// How many of the `release_pairs` behind an album's link to a master are left.
    pub fn surviving_pairs(&self, rg_id: i32, master_id: u32, release_pairs: u32) -> u32 {
        let refused = self.pairs_per_master.get(&(rg_id, master_id));
        release_pairs.saturating_sub(refused.copied().unwrap_or(0))
    }

    /// Whether only a reader's word on the album keeps these two releases together.
    pub fn only_read(&self, mb_release_id: i32, discogs_release_id: u32) -> bool {
        self.only_read_pairs
            .contains(&(mb_release_id, discogs_release_id))
    }

    /// Whether some of the `release_pairs` behind an album's link to a master are
    /// not in question.
    pub fn master_is_vouched(&self, rg_id: i32, master_id: u32, release_pairs: u32) -> bool {
        let doubtful = self.doubtful_per_master.get(&(rg_id, master_id));
        release_pairs > doubtful.copied().unwrap_or(0)
    }

    /// Whether a pair is not in question, though others of its Discogs release,
    /// which has no master, are.
    pub fn vouches_for_lone(&self, mb_release_id: i32, discogs_release_id: u32) -> bool {
        let doubtful = self.doubtful_lone.get(&discogs_release_id);
        doubtful.is_some_and(|rels| !rels.contains(&mb_release_id))
    }

    /// The refused pairs as TSV, so that they can be reviewed.
    pub fn to_tsv(&self) -> String {
        let mut out = String::from("mb_release_id\tdiscogs_release_id\n");
        for (rel_id, rid) in &self.release_pairs {
            let _ = writeln!(out, "{rel_id}\t{rid}");
        }
        out
    }

    /// The links that no one has read but should, as TSV: those kept on evidence that
    /// is often wrong, and those refused that may be right, because a name agrees or
    /// the album has no other link. Left out are those that `skip` names, and those
    /// that an album with a master does not use: its releases without one, and refused
    /// masters.
    pub fn to_read_tsv(
        &self,
        skip: impl Fn(&Place) -> bool,
        has_master: impl Fn(i32) -> bool,
        is_linked: impl Fn(i32) -> bool,
    ) -> String {
        let mut out = String::from(
            "rg_gid\tentry\tmb_release\tdc_release\tmb_print\tdc_print\tshares\twhy\n",
        );
        for (place @ (rg_id, entry), l) in &self.unread {
            let unused = has_master(*rg_id) && (l.backing.is_none() || entry.starts_with("dr:"));
            if unused || skip(place) {
                continue;
            }
            let why = match l.backing {
                Some(b) if b.is_weak(l.by_barcode) => b.label(),
                None if !is_linked(*rg_id) => "last link",
                None if l.names_agree => "refused, a name agrees",
                _ => continue,
            };
            let shares = if l.by_barcode { "barcode" } else { "catno" };
            out += &l.card.line(shares, why);
        }
        out
    }

    pub fn load(pg: &PgClient, verdicts: &LiveVerdicts) -> Result<Self, CompilerError> {
        let cte = pairs_cte();
        let mut mb_tracks: HashMap<i32, TrackList> = HashMap::new();
        pg.stream_copy(
            "code_links.mb_tracks",
            &format!(
                "{cte} \
                 SELECT m.release, COALESCE(t.name, ''), COALESCE(t.length, 0) \
                 FROM mb.track t JOIN mb.medium m ON m.id = t.medium \
                 WHERE m.release IN (SELECT rel FROM p) AND NOT t.is_data_track \
                 ORDER BY m.release, m.position, t.position"
            ),
            |row| {
                let rel_id = row.req_i32(0, "code_mb_tr")?;
                mb_tracks
                    .entry(rel_id)
                    .or_default()
                    .push(row.str_or_empty(1), row.opt_u32(2).unwrap_or(0));
                Ok(())
            },
        )?;

        let mut dc_tracks: HashMap<u32, TrackList> = HashMap::new();
        pg.stream_copy(
            "code_links.dc_tracks",
            &format!(
                "{cte} \
                 SELECT release_id, COALESCE(title, ''), COALESCE(duration_s, 0), \
                        btrim(COALESCE(position, '')) <> '' \
                 FROM discogs.release_track \
                 WHERE release_id IN (SELECT rid FROM p) \
                 ORDER BY release_id, seq"
            ),
            |row| {
                let rid = row.req_u32(0, "code_dc_tr")?;
                let dur_ms = row.opt_u32(2).unwrap_or(0).saturating_mul(1_000);
                let list = dc_tracks.entry(rid).or_default();
                if row.opt_bool(3).unwrap_or(false) {
                    list.push(row.str_or_empty(1), dur_ms);
                } else {
                    list.push_heading(dur_ms);
                }
                Ok(())
            },
        )?;

        let no_tracks = TrackList::default();
        let mut out = Self::default();
        pg.stream_copy(
            "code_links.pairs",
            &format!(
                "{cte} \
                 SELECT p.rel, p.rid, rg.id, COALESCE(d.master_id, 0), rg.name, r.name, \
                        COALESCE(d.title, ''), COALESCE(m.title, ''), \
                        p.shares_artist, rg.gid::text, r.gid::text, p.by_barcode, p.same_title \
                 FROM p \
                 JOIN mb.release r ON r.id = p.rel \
                 JOIN mb.release_group rg ON rg.id = r.release_group \
                 JOIN discogs.release d ON d.id = p.rid \
                 LEFT JOIN discogs.master m ON m.id = d.master_id"
            ),
            |row| {
                let rel_id = row.req_i32(0, "code_pair")?;
                let rid = row.req_u32(1, "code_pair")?;
                let rg_id = row.req_i32(2, "code_pair")?;
                let mid = row.opt_u32(3).filter(|&mid| mid > 0);
                let mb = mb_tracks.get(&rel_id).unwrap_or(&no_tracks);
                let dc = dc_tracks.get(&rid).unwrap_or(&no_tracks);
                let mb_titles = [row.str_or_empty(4), row.str_or_empty(5)];
                let dc_titles = [row.str_or_empty(6), row.str_or_empty(7)];
                let shares_artist = row.opt_bool(8).unwrap_or(false);
                let same_title = row.opt_bool(12).unwrap_or(false);
                let link = UnreadLink {
                    card: Card {
                        rg_gid: row.str_or_empty(9).to_owned(),
                        entry: verdicts.read_entry(rg_id, rid, mid),
                        mb_release: row.str_or_empty(10).to_owned(),
                        dc_release: rid,
                        mb_print: mb.print.with(row.str_or_empty(5)),
                        dc_print: dc.print.with(row.str_or_empty(6)),
                    },
                    backing: code_link_backing(&mb_titles, &dc_titles, shares_artist, mb, dc)
                        .or(same_title.then_some(Backing::SameTitle)),
                    by_barcode: row.opt_bool(11).unwrap_or(false),
                    names_agree: shares_artist || titles_overlap(&mb_titles, &dc_titles),
                    track_gap: mb.durs_ms.len().abs_diff(dc.durs_ms.len()),
                };
                match mid {
                    Some(mid) => {
                        *out.doubtful_per_master.entry((rg_id, mid)).or_insert(0) += 1;
                    }
                    None => {
                        out.doubtful_lone.entry(rid).or_default().insert(rel_id);
                    }
                }
                let place = (rg_id, link.card.entry.clone());
                let verdict = verdicts.on(rg_id, link.card.entry.clone());
                let is_unread = verdict == Verdict::Open || verdicts.is_old_refusal(&place);
                if verdict == Verdict::Refused && link.backing.is_some() {
                    out.read_as_refused.push(((rel_id, rid), place));
                }
                if verdict == Verdict::Same && link.backing.is_none() {
                    out.only_read_pairs.insert((rel_id, rid));
                }
                if verdict != Verdict::Same && link.backing.is_none() {
                    out.release_pairs.insert((rel_id, rid));
                    if let Some(mid) = mid {
                        *out.pairs_per_master.entry((rg_id, mid)).or_insert(0) += 1;
                    }
                }
                if is_unread {
                    out.unread
                        .entry((rg_id, link.card.entry.clone()))
                        .and_modify(|best| {
                            if link.rank() < best.rank() {
                                *best = link.clone();
                            }
                        })
                        .or_insert(link);
                }
                Ok(())
            },
        )?;
        Ok(out)
    }
}

impl UnreadLink {
    /// Lower speaks better for the link.
    fn rank(&self) -> impl Ord + '_ {
        (
            self.backing.is_none(),
            self.backing,
            !self.by_barcode,
            self.track_gap,
            self.card.mb_release.as_str(),
            self.card.dc_release,
        )
    }
}

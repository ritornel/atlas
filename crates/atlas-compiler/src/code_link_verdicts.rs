//! `--code-link-verdicts`: what readers decided about an album and a Discogs
//! entry, whatever links the two, or if nothing does.
//!
//! A verdict holds as it was read: for its two releases, their album and entry, and
//! their titles and track titles. When any of that changes, it asks to be read again.
//! Until then "same" keeps its link and goes where its two releases go. Any other
//! verdict stays with its album and entry, as long as there are such. If a release is
//! no longer there, another stands in for it. Where several meet on one album and
//! entry, one "same" keeps the link.
//!
//! "Edition" says that an album is one release, whatever master Discogs gives that. It
//! is a "same" on `dr:<release>`, and a refusal of the master. While an album has an
//! edition in a master, its other verdicts on `dr:<release>` are about those releases
//! alone, too.
//!
//! Which refusals of a link by URL stand, and which old ones, is settled in `lookups`,
//! once it is known where each album has its credits from.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

use atlas_format::dur_ds::parse_uuid_bytes;

use crate::code_links::{Card, Print};
use crate::error::CompilerError;
use crate::pg::{PgClient, PgRow};

const HEADER: &str = "rg_gid\tentry\tverdict\tread_by\tmb_release\tdc_release\tmb_print\tdc_print\
                      \tbetter";

/// IDs that go on `psql`'s command line at once.
const BATCH: usize = 10_000;

/// Before the fingerprints of what no one has read as it is today.
const UNREAD: char = '?';

/// The word for a "same" on one release of a master.
const EDITION: &str = "edition";

/// Why `code_links_to_read.tsv` lists what was read before.
pub const READ_BEFORE: &str = "read before";
pub const URL_STAYS: &str = "refused, but now has a URL";

/// What a verdict does to a link. The README has the words. Where several meet, the
/// first of these counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Verdict {
    Same,
    /// A set and one of its discs, too, each have credits that are not the other's.
    Refused,
    /// Read, and left to the rules.
    Unclear,
    /// Left to the rules, because it was not read as it is today.
    Open,
}

/// The verdicts of one file.
#[derive(Debug, Default, Clone)]
pub struct CodeLinkVerdicts {
    rows: Vec<Row>,
}

#[derive(Debug, Clone)]
struct Row {
    card: Card,
    verdict: Verdict,
    word: String,
    read_by: String,
    /// The entry that fits the album better, or nothing.
    better: String,
}

impl Row {
    fn read_by_two_vendors(&self) -> bool {
        let vendors = self.read_by.split('+').map(|r| r.split('-').next());
        vendors.collect::<HashSet<_>>().len() > 1
    }

    fn is_edition(&self) -> bool {
        self.word == EDITION
    }

    fn line(&self) -> String {
        let (c, Self { word, read_by, .. }) = (&self.card, self);
        format!(
            "{}\t{}\t{word}\t{read_by}\t{}\t{}\t{}\t{}\t{}",
            c.rg_gid, c.entry, c.mb_release, c.dc_release, c.mb_print, c.dc_print, self.better
        )
    }
}

/// An album and an entry (`dm:<id>` or `dr:<id>`).
pub type Place = (i32, String);

/// What the verdicts come to today.
#[derive(Debug, Default)]
pub struct LiveVerdicts {
    pub by_place: BTreeMap<Place, Ruling>,
    /// The albums that have an edition, and its release: what was read as one, unless the
    /// album was also read as the whole entry, and each "same" on another release of the
    /// same master.
    editions: HashSet<(i32, u32)>,
    pub has_edition: HashSet<i32>,
    /// The file, brought up to date.
    pub file: String,
    /// Each "same" whose releases are gone, with the title of what is left, and each
    /// refusal of that kind by readers of two vendors.
    pub unplaced: String,
}

#[derive(Debug)]
pub struct Ruling {
    pub verdict: Verdict,
    /// What the readers wrote.
    pub word: String,
    /// The two releases that speak for it.
    pub card: Card,
    pub mb_release_id: i32,
    /// Why it should be read again.
    pub ask: Option<&'static str>,
    /// Whether a "same" here is as it was read.
    pub is_sure: bool,
    /// Whether the crosswalk links the two, and by a URL. `lookups` fills this in.
    pub is_linked: bool,
    pub by_url: bool,
    /// Whether readers of two vendors refused it, and if so, whether that is as it was
    /// read.
    pub by_two: Option<bool>,
}

/// A release as either catalogue has it today.
struct Side {
    /// Its MBID or Discogs ID.
    key: String,
    id: i32,
    /// Its album, or its master or 0.
    parent: i32,
    /// The album's MBID, or the entry.
    parent_key: String,
    title: String,
    print: Print,
}

/// A verdict, and where its two releases are today.
#[derive(Clone)]
struct Held<'a> {
    row: &'a Row,
    verdict: Verdict,
    mb: &'a Side,
    /// The master of its Discogs release.
    master_id: Option<u32>,
    now: Card,
    /// Something is not as it was read, or another release stands in.
    changed: bool,
}

impl Held<'_> {
    /// Which of two on one pair counts: "edition", or "same", or what is as it was read,
    /// or what two vendors read.
    fn rank(&self) -> impl Ord + use<> {
        let one_vendor = !self.row.read_by_two_vendors();
        let is_right = (self.verdict == Verdict::Same, self.row.is_edition());
        (
            Reverse(is_right),
            self.changed,
            one_vendor,
            self.row.card.pair(),
        )
    }
}

impl CodeLinkVerdicts {
    pub fn load_file(path: &Path) -> Result<Self, CompilerError> {
        let raw = fs::read_to_string(path)
            .map_err(|e| CompilerError::io(path.display().to_string(), e))?;
        Self::parse(&raw)
    }

    pub fn parse(raw: &str) -> Result<Self, CompilerError> {
        let bad = |n: usize, what: &str| {
            CompilerError::InvalidArgs(format!("code-link-verdicts line {}: {what}", n + 1))
        };
        let mut lines = raw.lines().enumerate();
        if lines.next().map(|(_, l)| l) != Some(HEADER) {
            return Err(bad(0, "unexpected header"));
        }
        let mut seen = HashSet::new();
        let mut rows = Vec::new();
        for (n, line) in lines {
            let cols: Vec<&str> = line.split('\t').collect();
            let [rg, entry, word, read_by, mb, dc, mb_print, dc_print, better] = cols[..] else {
                return Err(bad(n, "expected 9 columns"));
            };
            if parse_uuid_bytes(rg).is_err() || parse_uuid_bytes(mb).is_err() {
                return Err(bad(n, "bad MBID"));
            }
            let lower = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
            let named = |r: &str| {
                let (vendor, model) = r.split_once('-').unwrap_or_default();
                let model_char = |c| lower(c) || ".-".contains(c);
                !vendor.is_empty()
                    && vendor.chars().all(lower)
                    && !model.is_empty()
                    && model.chars().all(model_char)
            };
            if !read_by.split('+').all(named) {
                return Err(bad(n, "a reader is not called vendor-model"));
            }
            if !seen.insert((mb, dc)) {
                return Err(bad(n, "a second verdict on these two releases"));
            }
            let verdict = match word {
                "same" | EDITION => Verdict::Same,
                "holds" | "part" | "related" | "different" => Verdict::Refused,
                "unclear" => Verdict::Unclear,
                _ => return Err(bad(n, "unknown verdict")),
            };
            let refused = verdict == Verdict::Refused;
            if !better.is_empty() && !(refused && split_entry(better).is_some()) {
                return Err(bad(n, "a better entry that is none"));
            }
            let row = Row {
                card: Card {
                    rg_gid: rg.to_owned(),
                    entry: entry.to_owned(),
                    mb_release: mb.to_owned(),
                    dc_release: dc.parse().map_err(|_| bad(n, "bad Discogs release"))?,
                    mb_print: mb_print.to_owned(),
                    dc_print: dc_print.to_owned(),
                },
                verdict,
                word: word.to_owned(),
                read_by: read_by.to_owned(),
                better: better.to_owned(),
            };
            let own = entry_key(None, row.card.dc_release);
            if row.is_edition() && (row.card.entry != own || !row.read_by_two_vendors()) {
                return Err(bad(
                    n,
                    "an edition is on dr:<its release>, and read by two vendors",
                ));
            }
            rows.push(row);
        }
        Ok(Self { rows })
    }

    /// Checks every row against the mirror.
    pub fn resolve(&self, pg: &PgClient) -> Result<LiveVerdicts, CompilerError> {
        // The release that speaks for a row, if it is still where the verdict is.
        let here = |r: &Row, side: Option<&'_ Side>, parent: &str| {
            side.is_some_and(|s| r.verdict == Verdict::Same || s.parent_key == parent)
        };
        let gids = self.rows.iter().map(|r| r.card.mb_release.clone());
        let mb = load(pg, MB, MB_BY_GID, gids.collect())?;
        let mb_here = |r: &Row| here(r, mb.get(&r.card.mb_release), &r.card.rg_gid);
        let gone = self.rows.iter().filter(|r| !mb_here(r));
        let albums = gone.map(|r| r.card.rg_gid.clone());
        let mb_heirs = by_parent(load(pg, MB, MB_HEIRS, albums.collect())?);
        let dc_key = |r: &Row| r.card.dc_release.to_string();
        let dc = load(pg, DC, DC_BY_ID, self.rows.iter().map(dc_key).collect())?;
        let dc_here = |r: &Row| here(r, dc.get(&dc_key(r)), &r.card.entry);
        let gone = self.rows.iter().filter(|r| !dc_here(r));
        let masters = gone.filter_map(|r| r.card.entry.strip_prefix("dm:"));
        let dc_heirs = by_parent(load(
            pg,
            DC,
            DC_HEIRS,
            masters.map(str::to_owned).collect(),
        )?);
        let sides = |row: &Row| {
            let was = &row.card;
            let m = mb.get(&was.mb_release).filter(|_| mb_here(row));
            let m = m.or_else(|| mb_heirs.get(&was.rg_gid));
            let m = m.or_else(|| mb.get(&was.mb_release));
            let d = dc.get(&dc_key(row)).filter(|_| dc_here(row));
            let d = d.or_else(|| dc_heirs.get(&was.entry));
            let d = d.or_else(|| dc.get(&dc_key(row)));
            (m, d)
        };
        // The albums that have an edition in a master, and that master.
        let split = self.rows.iter().filter(|row| row.is_edition());
        let split = split.filter_map(|row| match sides(row) {
            (Some(m), Some(d)) if d.parent > 0 => Some((m.parent, d.parent)),
            _ => None,
        });
        let split: HashSet<(i32, i32)> = split.collect();
        let mut unplaced = format!("{HEADER}\tmb_title\tdc_title\n");
        // What a pair of releases as they are today was read as.
        let mut held: BTreeMap<(String, u32), Held> = BTreeMap::new();
        let mut file: Vec<Row> = Vec::new();
        for row in &self.rows {
            let (was, is_same) = (&row.card, row.verdict == Verdict::Same);
            let (m, d) = sides(row);
            let (Some(m), Some(d)) = (m, d) else {
                let mut kept = row.clone();
                if is_same || row.read_by_two_vendors() {
                    (kept.card.mb_print, kept.card.dc_print) = Default::default();
                    let title = |side: Option<&Side>| side.map_or("", |s| &s.title).to_owned();
                    unplaced += &format!("{}\t{}\t{}\n", row.line(), title(m), title(d));
                }
                file.push(kept);
                continue;
            };
            let mut now = card(m, d);
            let own = entry_key(None, now.dc_release);
            if row.is_edition() || (was.entry == own && split.contains(&(m.parent, d.parent))) {
                now.entry = own;
            }
            let changed = now != *was;
            let unclear = changed && row.verdict == Verdict::Unclear;
            let pair = now.pair();
            let new = Held {
                row,
                verdict: if unclear { Verdict::Open } else { row.verdict },
                mb: m,
                master_id: u32::try_from(d.parent).ok().filter(|&mid| mid > 0),
                now,
                changed,
            };
            // A stand-in may have been read itself.
            if held.get(&pair).is_none_or(|h| new.rank() < h.rank()) {
                held.insert(pair, new);
            }
        }

        let mut places: BTreeMap<Place, Vec<Held>> = BTreeMap::new();
        let mut as_editions: Vec<Held> = Vec::new();
        for h in held.into_values() {
            // The file has it under its name of today. Until it is read again its
            // fingerprints have a mark.
            let mut row = h.row.clone();
            row.card.clone_from(&h.now);
            if h.changed {
                row.card.mb_print.insert(0, UNREAD);
                row.card.dc_print.insert(0, UNREAD);
            }
            file.push(row);
            // A "same" on a release that has joined a split master is an edition, too.
            let has_joined = h.master_id.is_some() && h.now.entry.starts_with("dr:");
            if h.verdict == Verdict::Same && (has_joined || h.row.is_edition()) {
                as_editions.push(h);
                continue;
            }
            let place = (h.mb.parent, h.now.entry.clone());
            places.entry(place).or_default().push(h);
        }
        let mut editions = HashSet::new();
        for h in as_editions {
            let rg_id = h.mb.parent;
            if h.master_id.is_some() {
                let master = entry_key(h.master_id, 0);
                let whole = (rg_id, master.clone());
                let whole = places.entry(whole).or_default();
                // What was also read as the whole entry has it whole.
                if whole.iter().any(|h| h.verdict == Verdict::Same) {
                    continue;
                }
                let mut rest = h.clone();
                rest.now.entry = master;
                // It stays refused while the edition waits to be read again.
                (rest.verdict, rest.changed) = (Verdict::Refused, false);
                whole.push(rest);
            }
            editions.insert((rg_id, h.now.dc_release));
            let place = (rg_id, h.now.entry.clone());
            places.entry(place).or_default().push(h);
        }

        let mut by_place = BTreeMap::new();
        for (place, here) in places {
            let same = || here.iter().filter(|h| h.verdict == Verdict::Same);
            let refusals = || here.iter().filter(|h| h.verdict == Verdict::Refused);
            // Every "same" that has changed is read again. Any other verdict that has
            // counts only if there is none that has not.
            let rank = |h: &&Held| {
                let is_same = h.verdict == Verdict::Same;
                let order = (h.verdict, !h.row.is_edition(), h.now.pair());
                (!is_same, h.changed != is_same, order)
            };
            let Some(first) = here.iter().min_by_key(rank) else {
                continue;
            };
            let by_two = refusals().filter(|h| h.row.read_by_two_vendors());
            let ruling = Ruling {
                verdict: first.verdict,
                word: first.row.word.clone(),
                card: first.now.clone(),
                mb_release_id: first.mb.id,
                ask: first.changed.then_some(READ_BEFORE),
                is_sure: same().any(|h| !h.changed),
                is_linked: false,
                by_url: false,
                by_two: by_two.map(|h| !h.changed).max(),
            };
            by_place.insert(place, ruling);
        }
        file.sort_by_cached_key(|r| (r.card.rg_gid.clone(), r.card.entry.clone(), r.card.pair()));
        let lines: String = file.iter().map(|row| row.line() + "\n").collect();
        Ok(LiveVerdicts {
            by_place,
            has_edition: editions.iter().map(|e| e.0).collect(),
            editions,
            file: format!("{HEADER}\n{lines}"),
            unplaced,
        })
    }
}

impl LiveVerdicts {
    pub fn on(&self, rg_id: i32, entry: String) -> Verdict {
        let ruling = self.by_place.get(&(rg_id, entry));
        ruling.map_or(Verdict::Open, |r| r.verdict)
    }

    /// Whether this release is an edition that the album has. See `editions`.
    pub fn is_edition(&self, rg_id: i32, dc_release: u32) -> bool {
        self.editions.contains(&(rg_id, dc_release))
    }

    /// The entry that a verdict on an album and a release has: the release, if that was
    /// read by itself, or its master.
    pub fn read_entry(&self, rg_id: i32, dc_release: u32, master_id: Option<u32>) -> String {
        let own = entry_key(None, dc_release);
        match self.by_place.contains_key(&(rg_id, own.clone())) {
            true => own,
            false => entry_key(master_id, dc_release),
        }
    }

    /// Whether the album has an edition of this entry, and not the rest.
    pub fn is_split(&self, rg_id: i32, entry: String) -> bool {
        let ruling = self.by_place.get(&(rg_id, entry));
        ruling.is_some_and(|r| r.verdict == Verdict::Refused && r.word == EDITION)
    }

    pub fn with(&self, verdict: Verdict) -> impl Iterator<Item = (&Place, &Ruling)> {
        self.by_place.iter().filter(move |r| r.1.verdict == verdict)
    }

    /// Whether a refusal has to be read again, and may not stand.
    pub fn is_old_refusal(&self, place: &Place) -> bool {
        let ruling = self.by_place.get(place);
        ruling.is_some_and(|r| r.verdict == Verdict::Refused && r.ask.is_some())
    }

    pub fn has_link(&mut self, rg_id: i32, entry: String, by_url: bool) {
        if let Some(ruling) = self.by_place.get_mut(&(rg_id, entry)) {
            ruling.is_linked = true;
            ruling.by_url |= by_url;
        }
    }
}

/// What links an album and an entry: two releases, by MBID and Discogs ID, or only the
/// album's MBID and the master.
#[derive(Debug)]
pub enum Tie {
    Releases(String, u32),
    Parents(String, u32),
}

/// What a reader needs to see of each link: its own two releases, or one of the album
/// and one of the master.
pub fn cards(
    pg: &PgClient,
    ties: BTreeMap<Place, (Tie, bool)>,
) -> Result<BTreeMap<Place, (Card, bool)>, CompilerError> {
    let (mut mb, mut dc): (BTreeSet<_>, BTreeSet<_>) = Default::default();
    let (mut albums, mut masters): (BTreeSet<_>, BTreeSet<_>) = Default::default();
    for (tie, _) in ties.values() {
        let (gids, ids, (gid, id)) = match tie {
            Tie::Releases(gid, id) => (&mut mb, &mut dc, (gid, id)),
            Tie::Parents(gid, id) => (&mut albums, &mut masters, (gid, id)),
        };
        gids.insert(gid.clone());
        ids.insert(id.to_string());
    }
    let (mb, dc) = (load(pg, MB, MB_BY_GID, mb)?, load(pg, DC, DC_BY_ID, dc)?);
    let albums = by_parent(load(pg, MB, MB_HEIRS, albums)?);
    let masters = by_parent(load(pg, DC, DC_HEIRS, masters)?);
    let card_of = |(place, (tie, by_url)): (Place, (Tie, bool))| {
        let (m, d) = match tie {
            Tie::Releases(gid, id) => (mb.get(&gid), dc.get(&id.to_string())),
            Tie::Parents(gid, id) => (albums.get(&gid), masters.get(&format!("dm:{id}"))),
        };
        Some((place, (card(m?, d?), by_url)))
    };
    Ok(ties.into_iter().filter_map(card_of).collect())
}

fn card(m: &Side, d: &Side) -> Card {
    Card {
        rg_gid: m.parent_key.clone(),
        entry: d.parent_key.clone(),
        mb_release: m.key.clone(),
        dc_release: d.id.unsigned_abs(),
        mb_print: m.print.with(&m.title),
        dc_print: d.print.with(&d.title),
    }
}

/// `dm:<master>`, or `dr:<release>` for a release without one.
pub fn entry_key(master_id: Option<u32>, dc_release: u32) -> String {
    master_id.map_or_else(|| format!("dr:{dc_release}"), |mid| format!("dm:{mid}"))
}

/// The master or the release without one that an entry names.
pub fn split_entry(entry: &str) -> Option<(Option<u32>, u32)> {
    match entry.split_once(':')? {
        ("dm", id) => id.parse().ok().map(|id| (Some(id), 0)),
        ("dr", id) => id.parse().ok().map(|id| (None, id)),
        _ => None,
    }
}

const MB_BY_GID: &str = "r.gid = ANY('{IDS}'::uuid[])";
const DC_BY_ID: &str = "d.id = ANY('{IDS}'::int[])";

/// One release of each album or master.
const MB_HEIRS: &str = "r.id IN (SELECT min(x.id) FROM mb.release x \
                        JOIN mb.release_group g ON g.id = x.release_group \
                        WHERE g.gid = ANY('{IDS}'::uuid[]) GROUP BY g.id)";
const DC_HEIRS: &str = "d.id IN (SELECT min(id) FROM discogs.release \
                        WHERE master_id = ANY('{IDS}'::int[]) GROUP BY master_id)";

/// Runs a query for some of the IDs at a time.
fn in_batches(
    pg: &PgClient,
    hint: &str,
    sql: &str,
    ids: BTreeSet<String>,
    mut on_row: impl FnMut(&PgRow) -> Result<(), CompilerError>,
) -> Result<(), CompilerError> {
    let ids: Vec<String> = ids.into_iter().collect();
    for batch in ids.chunks(BATCH) {
        pg.stream_copy(hint, &sql.replace("IDS", &batch.join(",")), &mut on_row)?;
    }
    Ok(())
}

const MB: &str = "SELECT r.gid::text, r.id, r.release_group, rg.gid::text, r.name, \
                         t.id IS NOT NULL, COALESCE(t.name, '') \
                  FROM mb.release r \
                  JOIN mb.release_group rg ON rg.id = r.release_group \
                  LEFT JOIN mb.medium m ON m.release = r.id \
                  LEFT JOIN mb.track t ON t.medium = m.id AND NOT t.is_data_track \
                  WHERE {WHICH} \
                  ORDER BY r.id, m.position, t.position";

const DC: &str = "SELECT d.id::text, d.id, COALESCE(d.master_id, 0), \
                         COALESCE('dm:' || NULLIF(d.master_id, 0), 'dr:' || d.id), \
                         COALESCE(d.title, ''), t.release_id IS NOT NULL, COALESCE(t.title, '') \
                  FROM discogs.release d \
                  LEFT JOIN discogs.release_track t \
                    ON t.release_id = d.id AND btrim(COALESCE(t.position, '')) <> '' \
                  WHERE {WHICH} \
                  ORDER BY d.id, t.seq";

/// Releases with their tracks, by MBID or Discogs ID.
fn load(
    pg: &PgClient,
    sql: &str,
    which: &str,
    ids: BTreeSet<String>,
) -> Result<HashMap<String, Side>, CompilerError> {
    let mut out: HashMap<String, Side> = HashMap::new();
    let sql = sql.replace("{WHICH}", which);
    in_batches(pg, "verdicts.releases", &sql, ids, |row| {
        let key = row.str_or_empty(0);
        if !out.contains_key(key) {
            let side = Side {
                key: key.to_owned(),
                id: row.req_i32(1, "verdict_release")?,
                parent: row.req_i32(2, "verdict_release")?,
                parent_key: row.str_or_empty(3).to_owned(),
                title: row.str_or_empty(4).to_owned(),
                print: Print::default(),
            };
            out.insert(key.to_owned(), side);
        }
        if let Some(side) = out.get_mut(key).filter(|_| row.opt_bool(5) == Some(true)) {
            side.print.add(row.str_or_empty(6));
        }
        Ok(())
    })?;
    Ok(out)
}

fn by_parent(sides: HashMap<String, Side>) -> HashMap<String, Side> {
    let sides = sides.into_values();
    sides.map(|s| (s.parent_key.clone(), s)).collect()
}

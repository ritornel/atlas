//! Links for the albums that the crosswalk, the readers and the derived linker leave
//! without one, in five steps from the safest down.
//!
//! An album's own data and an entry's are compared on the two editions that fit best.
//! A step links a pair if its test lets the pair through, neither side has a link by
//! then, and each side is the other's best. If two albums fit an entry equally well, it
//! gets none. If two entries fit an album equally well, the one with the lower ID counts,
//! where a release without a master has a negative ID.
//!
//! The tests are frozen as they were when an outside reader judged them, step by step.
//! A step that fails is left out (`LEFT_OUT`) and not repaired.

use std::collections::{BTreeSet, HashMap, HashSet};

use atlas_credits::normalise::clean_discogs_spelling;
use atlas_format::dur_ds::{format_uuid_bytes, parse_uuid_bytes};
use atlas_format::sentinels::{
    DISCOGS_NO_ARTIST, DISCOGS_UNKNOWN_ARTIST, DISCOGS_VARIOUS, MB_UNKNOWN, MB_VARIOUS_ARTISTS,
};
use rayon::prelude::*;

use crate::builders::derived_links::{DerivedLinksMap, LinkOverrides};
use crate::builders::link_keys::{Keys, hash};
use crate::code_link_verdicts::entry_key;
use crate::error::CompilerError;
use crate::lookups::SharedLookups;
use crate::pg::{PgClient, parse_pg_text_array, parse_pg_u32_array};

/// The steps that make no links, such as `"CE"`. They run all the same: what they would
/// have linked stays without a link and does not fall to a later step. D missed its mark
/// (`curation/missing-links/README.md`).
pub const LEFT_OUT: &str = "D";

type Test = fn(&Pair) -> bool;

const STEPS: [(char, Test); 5] = [
    // The same names, as many tracks. All titles or all lengths agree, and four in five
    // of the other.
    ('A', |p| {
        let titles = p.placed == p.mb_tracks && p.timed > 0 && p.fits();
        let lengths = p.fit == p.timed && 5 * p.timed >= 4 * p.mb_tracks && p.in_place();
        let one_track = p.mb_tracks == 1;
        p.same_names() && p.as_many() && (titles || lengths) && !(one_track && !p.as_many_artists)
    }),
    // The same names, all titles agree, no lengths, and the years are not apart.
    ('B', |p| {
        let titles = p.mb_tracks >= 2 && p.placed == p.mb_tracks;
        p.same_names() && p.as_many() && titles && p.timed == 0 && p.years != Years::Apart
    }),
    // The title is written differently, or one track title in five, or the years are apart.
    ('C', |p| {
        let names = p.artist && !p.one_of_several && p.title <= 2 && !p.numbers_differ;
        names && p.in_place() && p.fits() && (p.mb_tracks > 1 || p.timed > 0)
    }),
    // The track list alone, with one name: another title, number or artist.
    ('D', |p| {
        let enough = (p.mb_tracks >= 3 && p.timed >= 3) || (p.mb_tracks >= 6 && !p.one_of_several);
        (p.artist || p.title <= 2) && !p.volumes_differ && p.in_place() && p.fits() && enough
    }),
    // The same names and year, and half of the titles or no track list on one side. A
    // single is not the album of its name.
    ('E', |p| {
        let (short, long) = min_max(p.mb_tracks, p.dc_tracks);
        let single = p.is_single && p.dc_tracks >= 9;
        let half = short > 0 && 4 * short >= 3 * long && 2 * p.shared >= p.titles;
        let listed = half || (short == 0 && !p.is_various);
        p.same_names() && !single && p.years == Years::Agree && listed
    }),
];

/// Names shared by more pairs than this are left to the other searches.
const MAX_NAMESAKES: usize = 900;
/// A track title on more releases than this is not rare, and only the ten rarest count.
const MAX_RARE: u32 = 200;
const RAREST: usize = 10;
const MAX_TITLE_PAIRS: usize = 5_000;
/// Lengths may be this many seconds apart, and are looked up in steps of `LENGTH_STEP`.
const TOLERANCE: u16 = 3;
const LENGTH_STEP: u16 = 7;
/// Album titles without a key in common.
const NO_TITLE: u8 = u8::MAX;
/// MusicBrainz's release group type "Single".
const SINGLE: i32 = 2;

/// How a key belongs to an album (`Rel`). For titles it is `Keys::album`'s distance.
const LINKED: u8 = 0;
const NAMED: u8 = 1;
const SORTED: u8 = 2;

/// What else two editions may share.
const YEAR: u8 = 0;
const BARCODE: u8 = 1;
const LABEL: u8 = 2;
const LABEL_AND_NUMBER: u8 = 3;

/// Keys by album or artist, sorted before use. An album is a release group's ID, a
/// Discogs master's, or minus that of a release without a master.
type Rel = Vec<(i32, u64, u8)>;

fn of(rel: &[(i32, u64, u8)], id: i32) -> &[(i32, u64, u8)] {
    let rel = &rel[rel.partition_point(|r| r.0 < id)..];
    &rel[..rel.partition_point(|r| r.0 == id)]
}

/// Sorts, and keeps the closest of several ways to one key.
fn tidy(rel: &mut Rel) {
    rel.sort_unstable();
    rel.dedup_by_key(|r| (r.0, r.1));
}

/// Adds a key without letting repeats pile up.
fn add(rel: &mut Rel, row: (i32, u64, u8)) {
    if rel.len() == rel.capacity() {
        tidy(rel);
        rel.reserve(rel.len() + 1_024);
    }
    rel.push(row);
}

/// The least sum of kinds over the keys that both have.
fn closest(a: &[(i32, u64, u8)], b: &[(i32, u64, u8)]) -> Option<u8> {
    let shared = a.iter().filter_map(|x| {
        let at = b.binary_search_by_key(&x.1, |y| y.1).ok()?;
        Some(x.2 + b[at].2)
    });
    shared.min()
}

/// What an album's own title and credit say.
#[derive(Debug, Clone, Copy)]
struct Album {
    id: i32,
    /// Which set of numbers and which of volumes, by `Sets`.
    numbers: u32,
    volumes: u32,
    versions: u8,
    is_titled: bool,
    is_single: bool,
    is_various: bool,
    /// 0 where unknown.
    artists: u32,
}

/// Every set of words that a title had, with a number of its own.
type Sets = HashMap<Vec<String>, u32>;

fn number_of(sets: &mut Sets, set: Vec<String>) -> u32 {
    let next = sets.len() as u32;
    *sets.entry(set).or_insert(next)
}

#[derive(Debug, Clone, Copy)]
struct Release {
    album: i32,
    id: i32,
    year: u16,
    /// Its tracks in `Catalogue::tracks`, and after them the halves of their titles.
    first: u32,
    tracks: u16,
    halves: u16,
}

/// A track title's key, in halves so that a track takes six bytes and not eight.
type TitleKey = [u16; 2];

/// The track titles and lengths of one release, as they come in.
#[derive(Debug, Default)]
struct Listing {
    release: i32,
    tracks: Vec<(TitleKey, u16)>,
    halves: Vec<(TitleKey, u16)>,
}

impl Listing {
    /// A heading (`!is_track`) counts only for the halves of its title.
    fn push(&mut self, keys: &Keys, title: &str, secs: u16, is_track: bool) {
        let key = |t: &str| {
            let key = hash(keys.track(t));
            [key as u16, (key >> 16) as u16]
        };
        if is_track {
            self.tracks.push((key(title), secs));
        }
        if title.contains(" = ") {
            let halves = title.split(" = ").take(2);
            self.halves.extend(halves.map(|half| (key(half), 0)));
        }
    }

    fn distinct(&self) -> Vec<TitleKey> {
        distinct(self.tracks.iter().chain(&self.halves))
    }
}

fn distinct<'a>(rows: impl Iterator<Item = &'a (TitleKey, u16)>) -> Vec<TitleKey> {
    let mut keys: Vec<TitleKey> = rows.map(|r| r.0).collect();
    keys.sort_unstable();
    keys.dedup();
    keys
}

fn min_max(a: u32, b: u32) -> (u32, u32) {
    (a.min(b), a.max(b))
}

/// Of these places, how many have a length on both sides, and how many of those fit.
fn lengths<'a>(
    places: impl Iterator<Item = (&'a (TitleKey, u16), &'a (TitleKey, u16))>,
) -> (u32, u32) {
    let timed = places.filter(|(a, b)| a.1 > 0 && b.1 > 0);
    timed.fold((0, 0), |(timed, fit), (a, b)| {
        (timed + 1, fit + u32::from(a.1.abs_diff(b.1) <= TOLERANCE))
    })
}

fn in_common(a: &[TitleKey], b: &[TitleKey]) -> u32 {
    a.iter().filter(|k| b.binary_search(k).is_ok()).count() as u32
}

/// One side: the albums without a link, and what there is to compare.
#[derive(Debug, Default)]
struct Catalogue {
    albums: Vec<Album>,
    titles: Rel,
    artists: Rel,
    releases: Vec<Release>,
    tracks: Vec<(TitleKey, u16)>,
    /// Years, barcodes and labels.
    signs: Rel,
}

impl Catalogue {
    fn album(&self, id: i32) -> Option<&Album> {
        let at = self.albums.binary_search_by_key(&id, |a| a.id).ok()?;
        Some(&self.albums[at])
    }

    fn releases_of(&self, album: i32) -> &[Release] {
        let from = &self.releases[self.releases.partition_point(|r| r.album < album)..];
        &from[..from.partition_point(|r| r.album == album)]
    }

    fn tracks_of(&self, r: &Release) -> &[(TitleKey, u16)] {
        &self.tracks[r.first as usize..][..r.tracks.into()]
    }

    fn halves_of(&self, r: &Release) -> &[(TitleKey, u16)] {
        &self.tracks[r.first as usize + usize::from(r.tracks)..][..r.halves.into()]
    }

    fn new_album(&mut self, keys: &Keys, sets: &mut Sets, id: i32, title: &str) -> &mut Album {
        self.albums.push(Album {
            id,
            numbers: number_of(sets, keys.numbers(title)),
            volumes: number_of(sets, keys.volumes(title)),
            versions: keys.versions(title),
            is_titled: !title.is_empty(),
            is_single: false,
            is_various: false,
            artists: 0,
        });
        let last = self.albums.len() - 1;
        &mut self.albums[last]
    }

    fn new_release(&mut self, album: i32, id: i32, year: u16) {
        self.releases.push(Release {
            album,
            id,
            year,
            first: 0,
            tracks: 0,
            halves: 0,
        });
    }

    /// Files a track list with its release. If it is too long for that, the album is left
    /// alone.
    fn list(&mut self, listing: &Listing) {
        let by_id = |r: &Release| r.id;
        let Ok(at) = self.releases.binary_search_by_key(&listing.release, by_id) else {
            return;
        };
        let release = &mut self.releases[at];
        let first = u32::try_from(self.tracks.len());
        let (tracks, halves) = (listing.tracks.len(), listing.halves.len());
        let (Ok(first), Ok(tracks), Ok(halves)) = (first, tracks.try_into(), halves.try_into())
        else {
            let album = release.album;
            self.albums.retain(|a| a.id != album);
            return;
        };
        (release.first, release.tracks, release.halves) = (first, tracks, halves);
        self.tracks.extend(&listing.tracks);
        self.tracks.extend(&listing.halves);
    }

    /// Forgets the titles and releases of the albums that are not here any more.
    fn prune(&mut self) {
        let albums = &self.albums;
        let is_here = |id: i32| albums.binary_search_by_key(&id, |a| a.id).is_ok();
        self.titles.retain(|t| is_here(t.0));
        self.releases.retain(|r| is_here(r.album));
    }

    /// Sorts what has been read, the releases by ID until their tracks are filed, and
    /// gives back the memory that is not used.
    fn settle(&mut self) {
        self.albums.sort_unstable_by_key(|a| a.id);
        self.releases.sort_unstable_by_key(|r| r.id);
        self.albums.shrink_to_fit();
        self.releases.shrink_to_fit();
        for rel in [&mut self.titles, &mut self.artists] {
            tidy(rel);
            rel.shrink_to_fit();
        }
    }

    /// Every title key with every artist key of an album.
    fn names(&self, wanted: impl Fn(u64) -> bool + Sync) -> Vec<(u64, i32)> {
        let by_album = self.titles.par_chunk_by(|a, b| a.0 == b.0);
        let pairs = by_album.flat_map_iter(|titles| {
            let artists = of(&self.artists, titles[0].0);
            let both = titles
                .iter()
                .flat_map(move |t| artists.iter().map(move |a| (hash((t.1, a.1)), t.0)));
            both.filter(|n| wanted(n.0)).collect::<Vec<_>>()
        });
        let mut names: Vec<(u64, i32)> = pairs.collect();
        names.par_sort_unstable();
        names.dedup();
        names
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Years {
    /// Two editions within a year of each other.
    Agree,
    Unknown,
    Apart,
}

/// An album and an entry on the two editions that fit best.
#[derive(Debug, Clone, Copy)]
struct Pair {
    rg_id: i32,
    entry: i32,
    mb_release: i32,
    dc_release: i32,
    mb_tracks: u32,
    dc_tracks: u32,
    /// Different track titles on the side that has more.
    titles: u32,
    /// Track titles that both have, and those in the same place.
    shared: u32,
    placed: u32,
    /// Places with a length on both sides, and those where the two fit.
    timed: u32,
    fit: u32,
    /// How far the closest title key is from the two titles (`Keys::album`).
    title: u8,
    artist: bool,
    linked_artist: bool,
    /// Both name several artists and have only one in common.
    one_of_several: bool,
    as_many_artists: bool,
    /// The numbers, volumes or kinds of version in the two titles.
    numbers_differ: bool,
    volumes_differ: bool,
    is_single: bool,
    is_various: bool,
    years: Years,
    score: f64,
}

impl Pair {
    fn same_names(&self) -> bool {
        self.artist && !self.one_of_several && self.title == 0 && !self.numbers_differ
    }

    fn as_many(&self) -> bool {
        self.mb_tracks > 0 && self.mb_tracks == self.dc_tracks
    }

    /// Four in five track titles are in the same place.
    fn in_place(&self) -> bool {
        self.as_many() && 5 * self.placed >= 4 * self.mb_tracks
    }

    fn fits(&self) -> bool {
        5 * self.fit >= 4 * self.timed
    }
}

/// A Discogs title and its artists, the two arrays as PostgreSQL writes them.
#[derive(Debug, Clone, Copy)]
pub struct DcCredit<'a> {
    pub title: &'a str,
    pub ids: &'a str,
    pub names: &'a str,
}

impl DcCredit<'_> {
    fn artists(&self) -> (Vec<u32>, Vec<String>) {
        (
            parse_pg_u32_array(self.ids),
            parse_pg_text_array(self.names),
        )
    }
}

/// A link that a step made, for the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepLink {
    pub rg_gid: String,
    /// `dm:<id>` or `dr:<id>`.
    pub entry: String,
    pub step: char,
    /// The two editions that fit best.
    pub mb_release: String,
    pub dc_release: i32,
}

impl StepLink {
    pub fn to_tsv(links: &[Self]) -> String {
        let mut out = String::from("rg_gid\tentry\tstep\tmb_release\tdc_release\n");
        for l in links {
            let (rg, entry, mb) = (&l.rg_gid, &l.entry, &l.mb_release);
            out += &format!("{rg}\t{entry}\t{}\t{mb}\t{}\n", l.step, l.dc_release);
        }
        out
    }
}

/// Collects both catalogues, partly from what the derived linker streams anyway.
#[derive(Debug)]
pub struct LinkSteps {
    keys: Keys,
    sets: Sets,
    mb: Catalogue,
    dc: Catalogue,
    /// Albums and their artist credits.
    credits: Vec<(i32, i32)>,
    /// Albums, their artists, and what each is credited as there.
    casts: Vec<(i32, i32, u64)>,
    /// What each artist goes by.
    people: Rel,
    /// The same for the entries that name several artists.
    dc_casts: Rel,
    mb_title_keys: HashSet<u64>,
    mb_artist_keys: HashSet<u64>,
    mb_gids: HashMap<i32, [u8; 16]>,
    mb_rows: Vec<(i32, u32, u32, TitleKey, u16, bool)>,
    /// On how many Discogs releases each MusicBrainz track title is.
    frequency: HashMap<TitleKey, u32>,
    listing: Listing,
}

fn name_key(name: &str) -> u64 {
    hash(("name", name))
}

fn id_key(discogs_artist: u32) -> u64 {
    hash(("id", discogs_artist))
}

/// Various Artists is Discogs's Various, and [unknown] its Unknown Artist and No Artist.
fn nobody(discogs_artist: u32) -> Option<u64> {
    match discogs_artist {
        DISCOGS_VARIOUS => Some(hash(MB_VARIOUS_ARTISTS)),
        DISCOGS_UNKNOWN_ARTIST | DISCOGS_NO_ARTIST => Some(hash(MB_UNKNOWN)),
        _ => None,
    }
}

impl LinkSteps {
    pub fn new() -> Result<Self, CompilerError> {
        Ok(Self {
            keys: Keys::new()?,
            sets: Sets::new(),
            mb: Catalogue::default(),
            dc: Catalogue::default(),
            credits: Vec::new(),
            casts: Vec::new(),
            people: Rel::new(),
            dc_casts: Rel::new(),
            mb_title_keys: HashSet::new(),
            mb_artist_keys: HashSet::new(),
            mb_gids: HashMap::new(),
            mb_rows: Vec::new(),
            frequency: HashMap::new(),
            listing: Listing::default(),
        })
    }

    /// An album without a link: its ID, credit, type, artist and title.
    pub fn mb_album(&mut self, id: i32, credit: i32, kind: i32, artist: &str, title: &str) {
        let album = self.mb.new_album(&self.keys, &mut self.sets, id, title);
        album.is_single = kind == SINGLE;
        album.is_various = artist == "Various Artists";
        self.credits.push((id, credit));
        self.mb
            .artists
            .push((id, name_key(&self.keys.name(artist)), NAMED));
        self.mb_title(id, title);
    }

    fn mb_title(&mut self, id: i32, title: &str) {
        for (key, kind) in self.keys.album(title, 2) {
            add(&mut self.mb.titles, (id, key, kind));
        }
    }

    /// The releases of the albums, and everything their artists go by.
    pub fn read_musicbrainz(&mut self, pg: &PgClient) -> Result<(), CompilerError> {
        self.mb.albums.sort_unstable_by_key(|a| a.id);
        let sql =
            "SELECT id, release_group, name, COALESCE(barcode, ''), gid::text FROM mb.release";
        pg.stream_copy("link_steps.mb_releases", sql, |row| {
            let id = row.req_i32(0, "ls_mb_release")?;
            let album = row.req_i32(1, "ls_mb_release")?;
            if self.mb.album(album).is_some() {
                self.mb.new_release(album, id, 0);
                self.mb_title(album, row.str_or_empty(2));
                let barcode = self.keys.barcode(row.str_or_empty(3));
                self.mb.signs.extend(barcode.map(|b| (album, b, BARCODE)));
                if let Ok(gid) = parse_uuid_bytes(row.str_or_empty(4)) {
                    self.mb_gids.insert(id, gid);
                }
            }
            Ok(())
        })?;
        self.read_artists(pg)?;
        self.mb.settle();
        self.mb_title_keys = self.mb.titles.iter().map(|r| r.1).collect();
        self.mb_artist_keys = self.mb.artists.iter().map(|r| r.1).collect();
        Ok(())
    }

    fn read_artists(&mut self, pg: &PgClient) -> Result<(), CompilerError> {
        let keys = &self.keys;
        let credits: HashSet<i32> = self.credits.iter().map(|c| c.1).collect();
        let mut parts: HashMap<i32, Vec<(i32, u64)>> = HashMap::new();
        let sql = "SELECT artist_credit, artist, name FROM mb.artist_credit_name";
        pg.stream_copy("link_steps.credits", sql, |row| {
            let credit = row.req_i32(0, "ls_credit")?;
            if credits.contains(&credit) {
                let name = name_key(&keys.name(row.str_or_empty(2)));
                let part = (row.req_i32(1, "ls_credit")?, name);
                parts.entry(credit).or_default().push(part);
            }
            Ok(())
        })?;
        let artists: HashSet<i32> = parts.values().flatten().map(|p| p.0).collect();
        let mut people = Rel::new();
        let mut nobodies: HashMap<i32, u64> = HashMap::new();
        // Artists first and aliases after them: ID, name, sort name, MBID.
        for sql in [
            "SELECT id, name, sort_name, gid::text FROM mb.artist",
            "SELECT artist, name, sort_name FROM mb.artist_alias",
        ] {
            pg.stream_copy("link_steps.artist_names", sql, |row| {
                let id = row.req_i32(0, "ls_artist")?;
                if !artists.contains(&id) {
                    return Ok(());
                }
                let (name, sort) = (row.str_or_empty(1), row.str_or_empty(2));
                people.push((id, name_key(&keys.name(name)), NAMED));
                if sort != name && row.opt_str(2).is_some() {
                    people.push((id, name_key(&keys.name(sort)), SORTED));
                    let mut parts = sort.split(',').map(|p| p.trim_matches(' '));
                    if let (Some(last), Some(first)) = (parts.next(), parts.next()) {
                        let turned = format!("{first} {last}");
                        people.push((id, name_key(&keys.name(&turned)), SORTED));
                    }
                }
                if let Some(gid @ (MB_VARIOUS_ARTISTS | MB_UNKNOWN)) = row.opt_str(3) {
                    nobodies.insert(id, hash(gid));
                }
                Ok(())
            })?;
        }
        let sql = "SELECT mb_artist_id, discogs_artist_id FROM crosswalk.artist_mb_discogs";
        pg.stream_copy("link_steps.linked_artists", sql, |row| {
            let id = row.req_i32(0, "ls_linked_artist")?;
            if artists.contains(&id) {
                let linked = row.req_u32(1, "ls_linked_artist")?;
                people.push((id, id_key(linked), LINKED));
            }
            Ok(())
        })?;
        people.sort_unstable();
        people.dedup();

        for &(album, credit) in &self.credits {
            let parts = parts.get(&credit).map_or(&[][..], Vec::as_slice);
            for &(artist, credited) in parts {
                self.casts.push((album, artist, credited));
                if let Some(&nobody) = nobodies.get(&artist) {
                    self.mb.artists.push((album, nobody, NAMED));
                    continue;
                }
                self.mb.artists.push((album, credited, NAMED));
                let known = of(&people, artist).iter();
                let known = known.map(|k| (album, k.1, k.2.min(NAMED)));
                self.mb.artists.extend(known);
            }
            let cast: HashSet<i32> = parts.iter().map(|p| p.0).collect();
            if let Ok(at) = self.mb.albums.binary_search_by_key(&album, |a| a.id) {
                self.mb.albums[at].artists = cast.len() as u32;
            }
        }
        self.casts.sort_unstable();
        self.people = people;
        self.credits = Vec::new();
        Ok(())
    }

    /// One row of `mb.track`, in any order.
    pub fn mb_track(&mut self, release: i32, disc: u32, at: u32, title: &str, length_ms: u32) {
        let releases = &self.mb.releases;
        if releases.binary_search_by_key(&release, |r| r.id).is_err() {
            return;
        }
        let secs = ((length_ms + 500) / 1_000).min(u32::from(u16::MAX)) as u16;
        self.listing.push(&self.keys, title, secs, true);
        let rows = self
            .listing
            .tracks
            .drain(..)
            .map(|t| (release, disc, at, t.0, t.1, true));
        self.mb_rows.extend(rows);
        let rows = self
            .listing
            .halves
            .drain(..)
            .map(|t| (release, disc, at, t.0, 0, false));
        self.mb_rows.extend(rows);
    }

    pub fn end_mb_tracks(&mut self) {
        let mut rows = std::mem::take(&mut self.mb_rows);
        rows.par_sort_unstable();
        for release in rows.chunk_by(|a, b| a.0 == b.0) {
            self.listing.release = release[0].0;
            for &(_, _, _, key, secs, is_track) in release {
                let list = if is_track {
                    &mut self.listing.tracks
                } else {
                    &mut self.listing.halves
                };
                list.push((key, secs));
            }
            self.mb.list(&self.listing);
            self.listing.tracks.clear();
            self.listing.halves.clear();
        }
        self.frequency = self.mb.tracks.iter().map(|t| (t.0, 0)).collect();
    }

    pub fn dc_master(&mut self, id: u32, credit: DcCredit) {
        self.dc_names(id as i32, credit);
        self.dc_entry(id as i32, credit);
    }

    /// One row of `discogs.release`. The titles and artists of every release count for its
    /// entry.
    pub fn dc_release(&mut self, id: u32, master: u32, year: i32, credit: DcCredit) {
        let entry = if master > 0 {
            master as i32
        } else {
            -(id as i32)
        };
        self.dc
            .new_release(entry, id as i32, u16::try_from(year).unwrap_or(0));
        self.dc_names(entry, credit);
        if master == 0 {
            self.dc_entry(entry, credit);
        }
    }

    pub fn end_dc_releases(&mut self) {
        self.dc.settle();
        self.dc_casts.sort_unstable();
        (self.mb_title_keys, self.mb_artist_keys) = Default::default();
    }

    fn dc_names(&mut self, entry: i32, credit: DcCredit) {
        for (key, kind) in self.keys.album(credit.title, 3) {
            if self.mb_title_keys.contains(&key) {
                add(&mut self.dc.titles, (entry, key, kind));
            }
        }
        let (ids, names) = credit.artists();
        let mut artists: Vec<(u64, u8)> = Vec::new();
        for (&id, name) in ids.iter().zip(&names) {
            match nobody(id) {
                Some(nobody) => artists.push((nobody, NAMED)),
                None => artists.extend([
                    (id_key(id), LINKED),
                    (name_key(&self.keys.name(name)), NAMED),
                ]),
            }
        }
        if names.len() > 1 {
            let bare: Vec<&str> = names.iter().map(|n| clean_discogs_spelling(n)).collect();
            artists.push((name_key(&self.keys.name(&bare.join(" "))), NAMED));
        }
        for (key, kind) in artists {
            if self.mb_artist_keys.contains(&key) {
                add(&mut self.dc.artists, (entry, key, kind));
            }
        }
    }

    /// What the entry itself says, and not only one of its releases.
    fn dc_entry(&mut self, entry: i32, credit: DcCredit) {
        let (ids, names) = credit.artists();
        let several: HashSet<u32> = ids.iter().copied().collect();
        let sets = &mut self.sets;
        let album = self.dc.new_album(&self.keys, sets, entry, credit.title);
        album.artists = several.len() as u32;
        if several.len() > 1 {
            let linked = ids.iter().map(|&id| (entry, id_key(id), LINKED));
            self.dc_casts.extend(linked);
            let named = names.iter().map(|n| name_key(&self.keys.name(n)));
            self.dc_casts.extend(named.map(|key| (entry, key, NAMED)));
        }
    }

    /// One row of `discogs.release_track`, ordered by release and place.
    pub fn dc_track(&mut self, release: u32, title: &str, secs: u32, is_track: bool) {
        if self.listing.release != release as i32 {
            self.end_dc_release();
            self.listing.release = release as i32;
        }
        let secs = secs.min(u32::from(u16::MAX)) as u16;
        self.listing.push(&self.keys, title, secs, is_track);
    }

    fn end_dc_release(&mut self) {
        for key in self.listing.distinct() {
            if let Some(n) = self.frequency.get_mut(&key) {
                *n += 1;
            }
        }
        self.dc.list(&self.listing);
        self.listing.tracks.clear();
        self.listing.halves.clear();
    }

    /// Adds the links of every step but those left out to those there are.
    pub fn link(
        mut self,
        pg: &PgClient,
        lookups: &SharedLookups,
        overrides: &LinkOverrides,
        left_out: &str,
        derived: &mut DerivedLinksMap,
    ) -> Result<(), CompilerError> {
        self.end_dc_release();
        let gid = |id: i32| lookups.mb_rg_id_to_gid.get(&id).map(format_uuid_bytes);
        let is_free = |a: &Album| {
            gid(a.id).is_some_and(|g| !derived.mb_to_link.contains_key(&format!("m:{g}")))
        };
        self.mb.albums.retain(is_free);
        self.mb.prune();
        for side in [&mut self.mb, &mut self.dc] {
            side.releases.sort_unstable_by_key(|r| (r.album, r.id));
        }

        let mut found = self.namesakes();
        found.extend(self.by_rare_titles());
        found.extend(self.by_lengths());
        found.par_sort_unstable();
        found.dedup();
        // How an album credits an artist counts for others, too, if anything was found
        // for it.
        let searched: HashSet<i32> = found.iter().map(|f| f.0).collect();
        let credited = self.casts.iter().filter(|c| searched.contains(&c.0));
        self.people.extend(credited.map(|c| (c.1, c.2, NAMED)));
        self.people.sort_unstable();
        // Entries with an album count in the searches, as when the steps were judged.
        self.dc.albums.retain(|a| {
            let id = a.id.unsigned_abs();
            if a.id > 0 {
                !lookups.dc_master_to_rg_gid.contains_key(&id)
                    && !derived.dc_master_to_mb_key.contains_key(&id)
            } else {
                !lookups.dc_rel_to_mb_rel_id.contains_key(&id)
                    && !derived.dc_rel_to_mb_key.contains_key(&id)
            }
        });
        let pairs = found.par_iter().filter_map(|&(rg_id, entry)| {
            let pair = self.compare(rg_id, entry)?;
            STEPS.iter().any(|(_, test)| test(&pair)).then_some(pair)
        });
        let mut pairs: Vec<Pair> = pairs.collect();
        // Whatever readers said of a pair, and however long ago, it is not for the steps.
        pairs.retain(|p| {
            let entry = entry_of(p.entry);
            let denied = gid(p.rg_id)
                .is_none_or(|g| overrides.deny.contains(&(format!("m:{g}"), entry.clone())));
            !denied && !lookups.verdicts.by_place.contains_key(&(p.rg_id, entry))
        });
        self.read_signs(pg, &pairs)?;
        for pair in &mut pairs {
            self.score(pair);
        }

        let mut links = climb(&pairs, left_out);
        links.sort_by_cached_key(|(_, p)| gid(p.rg_id));
        for (step, p) in links {
            let mb_release = self.mb_gids.get(&p.mb_release).map(format_uuid_bytes);
            let (Some(rg_gid), Some(mb_release)) = (gid(p.rg_id), mb_release) else {
                continue;
            };
            derived.add_step_link(StepLink {
                rg_gid,
                entry: entry_of(p.entry),
                step,
                mb_release,
                dc_release: p.dc_release,
            });
        }
        Ok(())
    }

    /// Pairs with a title and an artist in common.
    fn namesakes(&self) -> Vec<(i32, i32)> {
        let mb = self.mb.names(|_| true);
        let dc = self
            .dc
            .names(|n| mb.binary_search_by_key(&n, |m| m.0).is_ok());
        let mut pairs = Vec::new();
        for entries in dc.chunk_by(|a, b| a.0 == b.0) {
            let from = &mb[mb.partition_point(|m| m.0 < entries[0].0)..];
            let albums = &from[..from.partition_point(|m| m.0 == entries[0].0)];
            if albums.len() * entries.len() <= MAX_NAMESAKES {
                pairs.extend(
                    entries
                        .iter()
                        .flat_map(|e| albums.iter().map(|a| (a.1, e.1))),
                );
            }
        }
        pairs
    }

    /// Pairs that share two of the album's rarest track titles, or one and an artist.
    fn by_rare_titles(&mut self) -> Vec<(i32, i32)> {
        let frequency = std::mem::take(&mut self.frequency);
        let rarest = |album: &Album| {
            let releases = self.mb.releases_of(album.id).iter();
            let keys =
                releases.flat_map(|r| self.mb.tracks_of(r).iter().chain(self.mb.halves_of(r)));
            let known = distinct(keys).into_iter().map(|k| (frequency[&k], k));
            let mut rare: Vec<_> = known.filter(|k| (1..=MAX_RARE).contains(&k.0)).collect();
            rare.sort_unstable();
            rare.truncate(RAREST);
            let id = album.id;
            rare.into_iter().map(move |(_, key)| (id, key))
        };
        let rare: Vec<(i32, TitleKey)> = self.mb.albums.par_iter().flat_map_iter(rarest).collect();
        drop(frequency);
        let mut wanted: HashMap<TitleKey, u32> = HashMap::new();
        for (_, key) in &rare {
            *wanted.entry(*key).or_default() += 1;
        }
        let on = |r: &Release| {
            let keys = self.dc.tracks_of(r).iter().chain(self.dc.halves_of(r));
            let keys = keys.filter(|k| wanted.contains_key(&k.0));
            keys.map(|k| (k.0, r.album)).collect::<Vec<_>>()
        };
        let mut index: Vec<(TitleKey, i32)> = Vec::new();
        for releases in self.dc.releases.chunks(1 << 20) {
            index.par_extend(releases.par_iter().flat_map_iter(on));
        }
        index.par_sort_unstable();
        index.dedup();
        let pairs = rare.par_chunk_by(|a, b| a.0 == b.0).flat_map_iter(|rare| {
            let album = rare[0].0;
            let mut entries: Vec<i32> = Vec::new();
            for (_, key) in rare {
                let from = &index[index.partition_point(|i| i.0 < *key)..];
                let with = &from[..from.partition_point(|i| i.0 == *key)];
                if with.len() * wanted[key] as usize <= MAX_TITLE_PAIRS {
                    entries.extend(with.iter().map(|i| i.1));
                }
            }
            entries.sort_unstable();
            let entries = entries.chunk_by(|a, b| a == b);
            let near = entries.filter(|e| e.len() > 1 || self.share_a_name(album, e[0]));
            near.map(|e| (album, e[0])).collect::<Vec<_>>()
        });
        pairs.collect()
    }

    /// Whether they share an artist who is somebody.
    fn share_a_name(&self, rg_id: i32, entry: i32) -> bool {
        let nobodies = [hash(MB_VARIOUS_ARTISTS), hash(MB_UNKNOWN)];
        let theirs = of(&self.dc.artists, entry);
        let shared = of(&self.mb.artists, rg_id).iter();
        let mut shared = shared.filter(|a| theirs.binary_search_by_key(&a.1, |t| t.1).is_ok());
        shared.any(|a| !nobodies.contains(&a.1))
    }

    /// Pairs of releases with as many tracks, five or more, four in five as long.
    fn by_lengths(&self) -> Vec<(i32, i32)> {
        let timed = |tracks: &[(TitleKey, u16)]| {
            let known = tracks.iter().filter(|t| t.1 > 0).count();
            tracks.len() >= 5
                && 5 * known >= 4 * tracks.len()
                && tracks[1..4].iter().all(|t| t.1 > 0)
        };
        let place = |(at, r): (usize, &Release)| {
            let tracks = self.dc.tracks_of(r);
            let steps = || [1, 2, 3].map(|i| tracks[i].1 / LENGTH_STEP);
            timed(tracks).then(|| ((r.tracks, steps()), at))
        };
        let releases = self.dc.releases.par_iter().enumerate();
        let mut index: Vec<((u16, [u16; 3]), usize)> = releases.filter_map(place).collect();
        index.par_sort_unstable();
        let near = |releases: &[Release]| {
            let mut entries = BTreeSet::new();
            for r in releases {
                let tracks = self.mb.tracks_of(r);
                if !timed(tracks) {
                    continue;
                }
                // Each of the three lengths can fall into the step below or above.
                let places = (0..8).map(|sides| {
                    let steps = [1, 2, 3].map(|i| match sides >> (i - 1) & 1 {
                        0 => tracks[i].1.saturating_sub(TOLERANCE) / LENGTH_STEP,
                        _ => tracks[i].1.saturating_add(TOLERANCE) / LENGTH_STEP,
                    });
                    (r.tracks, steps)
                });
                for place in places.collect::<BTreeSet<_>>() {
                    let from = &index[index.partition_point(|i| i.0 < place)..];
                    for (_, at) in from.iter().take_while(|i| i.0 == place) {
                        let d = &self.dc.releases[*at];
                        let (_, fit) = lengths(tracks.iter().zip(self.dc.tracks_of(d)));
                        if 5 * fit >= 4 * u32::from(r.tracks) {
                            entries.insert(d.album);
                        }
                    }
                }
            }
            let album = releases[0].album;
            entries.into_iter().map(move |entry| (album, entry))
        };
        let by_album = self.mb.releases.par_chunk_by(|a, b| a.album == b.album);
        by_album.flat_map_iter(near).collect()
    }

    /// Everything but the years and the score, on the two editions that fit best.
    fn compare(&self, rg_id: i32, entry: i32) -> Option<Pair> {
        let (mb, dc) = (self.mb.album(rg_id)?, self.dc.album(entry)?);
        let title = closest(of(&self.mb.titles, rg_id), of(&self.dc.titles, entry));
        let artist = closest(of(&self.mb.artists, rg_id), of(&self.dc.artists, entry));
        // If it is not known how many artists an entry has, it may have several.
        let several = mb.artists > 1 && dc.artists != 1;
        let volumes_differ = dc.is_titled && mb.volumes != dc.volumes;
        let names = Pair {
            rg_id,
            entry,
            mb_release: 0,
            dc_release: 0,
            mb_tracks: 0,
            dc_tracks: 0,
            titles: 0,
            shared: 0,
            placed: 0,
            timed: 0,
            fit: 0,
            title: title.unwrap_or(NO_TITLE),
            artist: artist.is_some(),
            linked_artist: artist == Some(LINKED),
            one_of_several: several && self.shared_cast(rg_id, entry) < 2,
            as_many_artists: mb.artists == dc.artists,
            numbers_differ: !dc.is_titled
                || volumes_differ
                || (mb.numbers, mb.versions) != (dc.numbers, dc.versions),
            volumes_differ,
            is_single: mb.is_single,
            is_various: mb.is_various && mb.artists == 1 && dc.artists <= 1,
            years: Years::Agree,
            score: f64::MIN,
        };
        // How many titles there are, and those with the halves of titles.
        let titles_of = |side: &Catalogue, r: &Release| {
            let tracks = side.tracks_of(r).iter();
            let titles = distinct(tracks.clone()).len() as u32;
            (titles, distinct(tracks.chain(side.halves_of(r))))
        };
        let entries = self.dc.releases_of(entry).iter();
        let entries: Vec<_> = entries.map(|d| (d, titles_of(&self.dc, d))).collect();
        let mut best = names;
        for m in self.mb.releases_of(rg_id) {
            let (titles, either) = titles_of(&self.mb, m);
            for (d, (dc_titles, dc_either)) in &entries {
                let (tracks, dc_tracks) = (self.mb.tracks_of(m), self.dc.tracks_of(d));
                let (fewer, more) = min_max(titles, *dc_titles);
                let shared = in_common(&either, dc_either).min(fewer);
                let as_many = m.tracks == d.tracks;
                let both = tracks.iter().zip(dc_tracks).filter(|_| as_many);
                let placed = both.clone().filter(|(a, b)| a.0 == b.0).count() as u32;
                let (timed, fit) = lengths(both);
                let long = f64::from(m.tracks.max(d.tracks).max(1));
                let score = f64::from(shared) / f64::from(more.max(1))
                    + 0.25 * f64::from(fit) / long
                    + if as_many && m.tracks > 0 { 0.05 } else { 0.0 }
                    + if d.tracks > 0 { 0.02 } else { 0.0 }
                    + if m.tracks > 0 { 0.02 } else { 0.0 }
                    - 1e-11 * f64::from(d.id);
                if score > best.score {
                    best = Pair {
                        mb_release: m.id,
                        dc_release: d.id,
                        mb_tracks: m.tracks.into(),
                        dc_tracks: d.tracks.into(),
                        titles: more,
                        shared,
                        placed,
                        timed,
                        fit,
                        score,
                        ..names
                    };
                }
            }
        }
        (best.dc_release > 0).then_some(best)
    }

    /// How many of the album's artists the entry names too.
    fn shared_cast(&self, rg_id: i32, entry: i32) -> usize {
        let theirs = of(&self.dc_casts, entry);
        let cast = &self.casts[self.casts.partition_point(|c| c.0 < rg_id)..];
        let cast = cast.iter().take_while(|c| c.0 == rg_id);
        let named = |artist: i32| {
            let mut names = of(&self.people, artist).iter().filter(|k| k.2 != SORTED);
            names.any(|k| theirs.binary_search_by_key(&k.1, |t| t.1).is_ok())
        };
        let mut cast: Vec<i32> = cast.map(|c| c.1).filter(|&a| named(a)).collect();
        cast.dedup();
        cast.len()
    }

    /// Reads the years, barcodes and labels of what is left.
    fn read_signs(&mut self, pg: &PgClient, pairs: &[Pair]) -> Result<(), CompilerError> {
        let keys = &self.keys;
        let editions = |side: &Catalogue, ids: HashSet<i32>| -> HashMap<i32, i32> {
            let releases = side.releases.iter().filter(|r| ids.contains(&r.album));
            releases.map(|r| (r.id, r.album)).collect()
        };
        let mb_editions = editions(&self.mb, pairs.iter().map(|p| p.rg_id).collect());
        let dc_editions = editions(&self.dc, pairs.iter().map(|p| p.entry).collect());
        let dated = self.dc.releases.iter().filter(|r| r.year > 1_000);
        let dated = dated.filter(|r| dc_editions.contains_key(&r.id));
        self.dc
            .signs
            .extend(dated.map(|r| (r.album, u64::from(r.year), YEAR)));

        let sql = "SELECT release, date_year FROM mb.release_country WHERE date_year > 0 \
                   UNION ALL \
                   SELECT release, date_year FROM mb.release_unknown_country WHERE date_year > 0";
        pg.stream_copy("link_steps.mb_years", sql, |row| {
            if let Some(&album) = mb_editions.get(&row.req_i32(0, "ls_mb_year")?) {
                let year = row.req_u32(1, "ls_mb_year")?;
                self.mb.signs.push((album, u64::from(year), YEAR));
            }
            Ok(())
        })?;
        let label = |signs: &mut Rel, album: i32, label: Option<&str>, number: Option<&str>| {
            let Some(label) = label.map(|l| keys.name(l)) else {
                return;
            };
            if !label.starts_with("notonlabel") {
                signs.push((album, hash(&label), LABEL));
            }
            let number = number.map(|n| hash((keys.catalogue_number(n), &label)));
            signs.extend(number.map(|n| (album, n, LABEL_AND_NUMBER)));
        };
        let sql = "SELECT x.release, l.name, x.catalog_number FROM mb.release_label x \
                   LEFT JOIN mb.label l ON l.id = x.label";
        pg.stream_copy("link_steps.mb_labels", sql, |row| {
            if let Some(&album) = mb_editions.get(&row.req_i32(0, "ls_mb_label")?) {
                label(&mut self.mb.signs, album, row.opt_str(1), row.opt_str(2));
            }
            Ok(())
        })?;
        let sql = "SELECT release_id, COALESCE(label_name, ''), COALESCE(catno, '') \
                   FROM discogs.release_label";
        pg.stream_copy("link_steps.dc_labels", sql, |row| {
            if let Some(&entry) = dc_editions.get(&row.req_i32(0, "ls_dc_label")?) {
                label(&mut self.dc.signs, entry, row.opt_str(1), row.opt_str(2));
            }
            Ok(())
        })?;
        let sql = "SELECT release_id, COALESCE(value, '') FROM discogs.release_identifier \
                   WHERE id_type = 'Barcode'";
        pg.stream_copy("link_steps.dc_barcodes", sql, |row| {
            if let Some(&entry) = dc_editions.get(&row.req_i32(0, "ls_dc_barcode")?) {
                let barcode = keys.barcode(row.str_or_empty(1));
                self.dc.signs.extend(barcode.map(|b| (entry, b, BARCODE)));
            }
            Ok(())
        })?;
        self.mb.signs.sort_unstable();
        self.dc.signs.sort_unstable();
        Ok(())
    }

    /// What the best pair is chosen by, and whether the years agree.
    fn score(&self, p: &mut Pair) {
        let ours = of(&self.mb.signs, p.rg_id);
        let theirs = of(&self.dc.signs, p.entry);
        let shares = |kind: u8| {
            let mut ours = ours.iter().filter(|s| s.2 == kind);
            let found = ours.any(|s| theirs.binary_search(&(p.entry, s.1, kind)).is_ok());
            f64::from(u8::from(found))
        };
        let apart = ours.iter().filter(|s| s.2 == YEAR).flat_map(|a| {
            let theirs = theirs.iter().filter(|s| s.2 == YEAR);
            theirs.map(|b| a.1.abs_diff(b.1))
        });
        let apart = apart.min();
        p.years = match apart {
            None => Years::Unknown,
            Some(..=1) => Years::Agree,
            Some(_) => Years::Apart,
        };
        let fit = if p.timed > 0 {
            f64::from(p.fit) / f64::from(p.timed)
        } else {
            0.5
        };
        let is = |yes: bool| f64::from(u8::from(yes));
        p.score = 4.0 * f64::from(p.shared) / f64::from(p.titles.max(1))
            + 2.0 * fit
            + is(p.as_many())
            + shares(LABEL_AND_NUMBER)
            + 0.5 * shares(LABEL)
            + shares(BARCODE)
            + 0.5 * is(p.title == 0)
            + 0.5 * is(p.linked_artist)
            - apart.unwrap_or(3).min(10) as f64 / 10.0;
    }
}

/// `dm:<id>` or `dr:<id>`.
fn entry_of(entry: i32) -> String {
    let id = entry.unsigned_abs();
    entry_key((entry > 0).then_some(id), id)
}

/// Runs the steps one after the other, and drops the links of those left out.
fn climb<'a>(pairs: &'a [Pair], left_out: &str) -> Vec<(char, &'a Pair)> {
    let (mut albums, mut entries) = (HashSet::new(), HashSet::new());
    let mut links: Vec<(char, &Pair)> = Vec::new();
    for (step, test) in STEPS {
        let open = pairs
            .iter()
            .filter(|p| test(p) && !albums.contains(&p.rg_id) && !entries.contains(&p.entry));
        let open: Vec<&Pair> = open.collect();
        let mut of_album: HashMap<i32, &Pair> = HashMap::new();
        // With how many albums have the entry's best score.
        let mut of_entry: HashMap<i32, (&Pair, u32)> = HashMap::new();
        for p in &open {
            let best = of_album.entry(p.rg_id).or_insert(p);
            if p.score > best.score || (p.score == best.score && p.entry < best.entry) {
                *best = p;
            }
            let best = of_entry.entry(p.entry).or_insert((p, 0));
            if p.score > best.0.score {
                *best = (p, 0);
            }
            best.1 += u32::from(p.score == best.0.score);
        }
        for (entry, (p, ties)) in of_entry {
            if ties == 1 && of_album[&p.rg_id].entry == entry {
                albums.insert(p.rg_id);
                entries.insert(entry);
                links.push((step, p));
            }
        }
    }
    links.retain(|l| !left_out.contains(l.0));
    links
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ten tracks that agree in everything but what `change` changes.
    fn pair(change: impl Fn(&mut Pair)) -> Pair {
        let mut p = Pair {
            rg_id: 1,
            entry: 50,
            mb_release: 11,
            dc_release: 501,
            mb_tracks: 10,
            dc_tracks: 10,
            titles: 10,
            shared: 10,
            placed: 10,
            timed: 10,
            fit: 10,
            title: 0,
            artist: true,
            linked_artist: true,
            one_of_several: false,
            as_many_artists: true,
            numbers_differ: false,
            volumes_differ: false,
            is_single: false,
            is_various: false,
            years: Years::Agree,
            score: 8.0,
        };
        change(&mut p);
        p
    }

    /// The first step that lets a pair through.
    fn step(change: impl Fn(&mut Pair)) -> Option<char> {
        let p = pair(change);
        STEPS.iter().find(|(_, test)| test(&p)).map(|s| s.0)
    }

    fn list(p: &mut Pair, tracks: u32, placed: u32, timed: u32, fit: u32) {
        (p.mb_tracks, p.dc_tracks, p.titles) = (tracks, tracks, tracks);
        (p.shared, p.placed, p.timed, p.fit) = (placed, placed, timed, fit);
        p.years = Years::Unknown;
    }

    #[test]
    fn test_step_a_needs_one_perfect_list_and_four_fifths_of_the_other() {
        assert_eq!(step(|p| list(p, 10, 10, 10, 8)), Some('A'));
        assert_eq!(step(|p| list(p, 10, 10, 10, 7)), None);
        assert_eq!(step(|p| list(p, 10, 10, 1, 1)), Some('A'));
        assert_eq!(step(|p| list(p, 10, 8, 8, 8)), Some('A'));
        // One title and one length off, or lengths for too few of the tracks.
        assert_eq!(step(|p| list(p, 10, 9, 10, 9)), Some('C'));
        assert_eq!(step(|p| list(p, 10, 8, 7, 7)), Some('C'));
        assert_eq!(step(|p| list(p, 10, 7, 10, 10)), None);
        // Years do not count, but another number of tracks does.
        assert_eq!(step(|p| p.years = Years::Apart), Some('A'));
        assert_eq!(step(|p| p.dc_tracks = 11), Some('E'));
        // A single track also needs as many artists.
        assert_eq!(step(|p| list(p, 1, 1, 1, 1)), Some('A'));
        let guest = |p: &mut Pair, tracks| {
            list(p, tracks, tracks, 1, 1);
            p.as_many_artists = false;
        };
        assert_eq!(step(|p| guest(p, 1)), Some('C'));
        assert_eq!(step(|p| guest(p, 2)), Some('A'));
    }

    #[test]
    fn test_step_b_takes_lists_without_lengths() {
        assert_eq!(step(|p| list(p, 2, 2, 0, 0)), Some('B'));
        assert_eq!(step(|p| list(p, 1, 1, 0, 0)), None);
        assert_eq!(step(|p| list(p, 10, 9, 0, 0)), Some('C'));
        let apart = |p: &mut Pair| {
            list(p, 2, 2, 0, 0);
            p.years = Years::Apart;
        };
        assert_eq!(step(apart), Some('C'));
    }

    #[test]
    fn test_step_c_forgives_the_title_and_one_track_in_five() {
        let title = |p: &mut Pair, title, placed, fit| {
            list(p, 5, placed, 5, fit);
            p.title = title;
        };
        assert_eq!(step(|p| title(p, 1, 5, 5)), Some('C'));
        assert_eq!(step(|p| title(p, 2, 4, 4)), Some('C'));
        assert_eq!(step(|p| title(p, 2, 3, 5)), None);
        assert_eq!(step(|p| title(p, 2, 5, 3)), None);
        // Another title takes the track list alone.
        assert_eq!(step(|p| title(p, 3, 5, 5)), Some('D'));
        let one = |p: &mut Pair, timed| {
            list(p, 1, 1, timed, timed);
            p.title = 1;
        };
        assert_eq!(step(|p| one(p, 1)), Some('C'));
        assert_eq!(step(|p| one(p, 0)), None);
    }

    #[test]
    fn test_step_d_needs_one_name_and_a_list_that_says_enough() {
        let other = |p: &mut Pair, tracks, timed| {
            list(p, tracks, tracks, timed, timed);
            p.numbers_differ = true;
        };
        assert_eq!(step(|p| other(p, 3, 3)), Some('D'));
        assert_eq!(step(|p| other(p, 5, 2)), None);
        assert_eq!(step(|p| other(p, 2, 2)), None);
        assert_eq!(step(|p| other(p, 6, 0)), Some('D'));
        // One artist of several needs the lengths too.
        let several = |p: &mut Pair, timed| {
            list(p, 6, 6, timed, timed);
            p.one_of_several = true;
        };
        assert_eq!(step(|p| several(p, 3)), Some('D'));
        assert_eq!(step(|p| several(p, 2)), None);
        // One name is enough, and none is not. Volumes always differ.
        assert_eq!(step(|p| p.artist = false), Some('D'));
        assert_eq!(step(|p| p.title = NO_TITLE), Some('D'));
        let nameless = |p: &mut Pair| (p.artist, p.title) = (false, 3);
        assert_eq!(step(nameless), None);
        let volume = |p: &mut Pair| (p.numbers_differ, p.volumes_differ) = (true, true);
        assert_eq!(step(volume), None);
        let loose = |p: &mut Pair, placed, fit| {
            list(p, 10, placed, 10, fit);
            p.numbers_differ = true;
        };
        assert_eq!(step(|p| loose(p, 8, 8)), Some('D'));
        assert_eq!(step(|p| loose(p, 7, 8)), None);
        assert_eq!(step(|p| loose(p, 8, 7)), None);
    }

    #[test]
    fn test_step_e_needs_the_year_and_half_of_the_titles() {
        let half = |p: &mut Pair, mb, dc, shared| {
            (p.mb_tracks, p.dc_tracks, p.titles) = (mb, dc, 10);
            (p.shared, p.placed, p.timed, p.fit) = (shared, 0, 0, 0);
        };
        assert_eq!(step(|p| half(p, 10, 10, 5)), Some('E'));
        assert_eq!(step(|p| half(p, 10, 10, 4)), None);
        assert_eq!(step(|p| half(p, 9, 12, 5)), Some('E'));
        assert_eq!(step(|p| half(p, 8, 11, 5)), None);
        for years in [Years::Unknown, Years::Apart] {
            let when = |p: &mut Pair| {
                half(p, 10, 10, 5);
                p.years = years;
            };
            assert_eq!(step(when), None);
        }
        // No track list on one side will do, unless the artist is Various.
        assert_eq!(step(|p| half(p, 0, 10, 0)), Some('E'));
        assert_eq!(step(|p| half(p, 10, 0, 0)), Some('E'));
        let various = |p: &mut Pair, tracks, shared| {
            half(p, tracks, 10, shared);
            p.is_various = true;
        };
        assert_eq!(step(|p| various(p, 0, 0)), None);
        assert_eq!(step(|p| various(p, 10, 5)), Some('E'));
        // A single is not the album of its name.
        let single = |p: &mut Pair, mb, dc| {
            half(p, mb, dc, 5);
            p.is_single = true;
        };
        assert_eq!(step(|p| single(p, 0, 8)), Some('E'));
        assert_eq!(step(|p| single(p, 0, 9)), None);
    }

    #[test]
    fn test_steps_a_b_c_and_e_need_both_names() {
        for (tracks, placed, timed) in [(4, 4, 2), (4, 4, 0), (5, 4, 0), (4, 2, 0)] {
            let with = |change: fn(&mut Pair)| {
                step(|p| {
                    list(p, tracks, placed, timed, timed);
                    p.years = Years::Agree;
                    change(p);
                })
            };
            assert!(with(|_| ()).is_some());
            assert_eq!(with(|p| p.artist = false), None);
            assert_eq!(with(|p| p.one_of_several = true), None);
            assert_eq!(with(|p| p.title = 3), None);
            assert_eq!(with(|p| p.numbers_differ = true), None);
        }
    }

    #[test]
    fn test_a_list_that_is_too_long_leaves_its_album_alone() {
        for (tracks, halves, is_left) in [
            (65_535, 65_535, true),
            (65_536, 0, false),
            (1, 65_536, false),
        ] {
            let mut side = Catalogue::default();
            side.new_release(5, 1, 0);
            let Ok(keys) = Keys::new() else { return };
            side.new_album(&keys, &mut Sets::new(), 5, "Harbour Songs");
            side.list(&Listing {
                release: 1,
                tracks: vec![([1, 0], 100); tracks],
                halves: vec![([2, 0], 0); halves],
            });
            assert_eq!(side.album(5).is_some(), is_left);
            let filed = side.tracks_of(&side.releases[0]).len();
            assert_eq!(filed, if is_left { tracks } else { 0 });
        }
    }

    fn links(pairs: &[Pair], left_out: &str) -> Vec<(char, i32, i32)> {
        let links = climb(pairs, left_out).into_iter();
        let mut links: Vec<_> = links.map(|(step, p)| (step, p.rg_id, p.entry)).collect();
        links.sort_unstable();
        links
    }

    fn at(rg_id: i32, entry: i32, score: f64) -> Pair {
        pair(|p| (p.rg_id, p.entry, p.score) = (rg_id, entry, score))
    }

    #[test]
    fn test_a_link_is_the_best_on_both_sides() {
        // Entry 50 fits album 1 better than 2, which gets its second best from a later step.
        let pairs = [
            at(1, 50, 8.0),
            at(2, 50, 7.0),
            at(2, 60, 6.0),
            at(1, 60, 5.0),
        ];
        assert_eq!(links(&pairs, ""), [('A', 1, 50), ('C', 2, 60)]);
        // Two albums fit an entry equally well: a tie links nothing.
        assert_eq!(links(&[at(1, 50, 8.0), at(2, 50, 8.0)], ""), []);
        // Two entries that fit one album equally well are no tie. The lower one is taken.
        assert_eq!(links(&[at(1, 60, 8.0), at(1, 50, 8.0)], ""), [('A', 1, 50)]);
        assert_eq!(links(&[at(1, 50, 8.0), at(1, -9, 8.0)], ""), [('A', 1, -9)]);
        // A tie for second place is none.
        let pairs = [at(2, 50, 7.0), at(3, 50, 7.0), at(1, 50, 8.0)];
        assert_eq!(links(&pairs, ""), [('A', 1, 50)]);
    }

    #[test]
    fn test_what_a_step_links_is_closed_to_later_steps_even_if_it_is_left_out() {
        let later = |rg_id, entry| {
            let mut p = at(rg_id, entry, 9.0);
            p.title = 1;
            p
        };
        // Step C would link both to something else, and step A comes first.
        let pairs = [at(1, 50, 8.0), later(1, 60), later(2, 50), later(3, 70)];
        assert_eq!(links(&pairs, ""), [('A', 1, 50), ('C', 3, 70)]);
        assert_eq!(links(&pairs, "A"), [('C', 3, 70)]);
        assert_eq!(links(&pairs, "CE"), [('A', 1, 50)]);
        // The pair itself passes the test of a later step, too, and still stays out.
        assert!(STEPS[2].1(&pairs[0]) && STEPS[3].1(&pairs[0]));
        assert_eq!(links(&pairs[..1], "A"), []);
    }
}

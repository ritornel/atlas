//! Credits from a Discogs set for one album in it, and from a single volume for
//! the album it is part of. Such an entry is no edition of the album: it has
//! people of other records, or lacks some of the album's. So the credits that are
//! on tracks of the album are taken, and the rest are left.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use atlas_credits::normalise::{normalise_title, plain};
use atlas_credits::positions::{normalise_position, split_on_to};
use atlas_credits::roles::{RoleClass, classify_discogs_role, split_discogs_role_text};
use atlas_credits::{DiscogsCreditRow, DiscogsPart, MbPart};

use crate::builders::derived_links::{DerivedLinksMap, MAX_TRACK_DUR_DIFF_MS};
use crate::code_link_verdicts::{LiveVerdicts, Verdict};
use crate::code_links::BILINGUAL;
use crate::discogs_xml::{ParsedDiscogsCredit, ParsedDiscogsRelease, ParsedDiscogsTrack};
use crate::error::CompilerError;
use crate::pg::PgClient;

/// How far apart the lengths of one recording are at most. Pressings differ in
/// silence, fades and rounding.
const MAX_GAP_MS: u32 = 10_000;

/// The same for the middle one of a whole record's gaps. Up to this, it may be the
/// pause between tracks, which only some count.
const MAX_MIDDLE_GAP_MS: u32 = 6_000;

/// How many pairs of a track and a line are compared at most.
const MAX_CELLS: usize = 4_000_000;

/// Words that say a recording is not the one an album is known for.
const VERSIONS: [&str; 8] = [
    "live concert concerts konzert vivo unplugged",
    "session sessions",
    "demo demos",
    "remix remixes remixed rmx",
    "mix mixed",
    "acoustic",
    "instrumental instrumentals",
    "rehearsal rehearsals outtake outtakes",
];

/// Which of `VERSIONS` a text has a word of.
fn versions(text: &str) -> BTreeSet<&'static str> {
    let text = text.to_lowercase();
    let words: HashSet<&str> = text.split(|c: char| !c.is_alphanumeric()).collect();
    let is_said = |version: &&str| version.split(' ').any(|w| words.contains(w));
    VERSIONS.into_iter().filter(is_said).collect()
}

/// A track of either side.
#[derive(Debug, Default, Clone)]
pub struct Track {
    title: String,
    /// The normalised title, and each side of one written as `A = B`.
    keys: Vec<String>,
    /// 0 where unknown.
    ms: u32,
}

impl Track {
    pub fn new(title: &str, ms: u32) -> Self {
        let names = std::iter::once(title).chain(title.split(BILINGUAL));
        let keys = names.map(|name| normalise_title(Some(name)));
        Self {
            title: title.to_owned(),
            keys: keys.filter(|key| !key.is_empty()).collect(),
            ms,
        }
    }

    /// How well two tracks agree, or -1 if they are not the same one. Titles that
    /// agree are not enough when the lengths are far apart: that is another version.
    /// Lengths alone will do only `if_unnamed`.
    fn agreement(&self, other: &Self, if_unnamed: bool) -> i32 {
        let gap = self.ms.abs_diff(other.ms);
        let timed = self.ms > 0 && other.ms > 0;
        let is_near = timed && gap <= MAX_TRACK_DUR_DIFF_MS;
        match self.keys.iter().any(|t| other.keys.contains(t)) {
            true if is_near => 3,
            true if !timed || gap <= MAX_GAP_MS => 2,
            false if is_near && if_unnamed => 1,
            _ => -1,
        }
    }
}

/// A run's score, and the `(track, line)` pairs in it that agree.
type Run = (i32, Vec<(usize, usize)>);

/// The best run of `lines` for `album`, in order on both sides. Every track or line
/// without a partner in between costs a point, which keeps the run in one place of
/// a set. Where several are equally good, only the pairs that all of them have.
pub fn align(album: &[Track], lines: &[Track]) -> Run {
    let (height, width) = (album.len(), lines.len());
    if height * width > MAX_CELLS {
        return (0, Vec::new());
    }
    // A title that is somewhere on the other side says where its track is. Lengths
    // that say otherwise are wrong, as in a mix whose lengths have slipped.
    let unnamed = |on: &[Track], other: &[Track]| -> Vec<bool> {
        let keys: HashSet<&String> = other.iter().flat_map(|t| &t.keys).collect();
        on.iter()
            .map(|t| !t.keys.iter().any(|k| keys.contains(k)))
            .collect()
    };
    let (tracks_unnamed, lines_unnamed) = (unnamed(album, lines), unnamed(lines, album));
    let agreement =
        |i: usize, j: usize| album[i].agreement(&lines[j], tracks_unnamed[i] && lines_unnamed[j]);
    // A run is a way through a grid, with a step for each track, line or pair of both.
    // This is the best score of a way that ends at each point.
    let scores = |agreement: &dyn Fn(usize, usize) -> i32| {
        let mut best = vec![0; (height + 1) * (width + 1)];
        for (i, j) in (0..height * width).map(|at| (at / width, at % width)) {
            let here = (i + 1) * (width + 1) + j + 1;
            let paired = best[here - width - 2] + agreement(i, j);
            let skipped = best[here - width - 1].max(best[here - 1]) - 1;
            best[here] = paired.max(skipped).max(0);
        }
        best
    };
    let up_to = scores(&agreement);
    let mut from = scores(&|i, j| agreement(height - 1 - i, width - 1 - j));
    from.reverse();
    let best = up_to.iter().copied().max().unwrap_or(0);

    // How many points and pairs of the best runs lie at each distance from the start.
    // They all have a pair if nothing else does at its distance, and none of them ends
    // before or starts after it.
    let mut passed = vec![0; height + width + 1];
    let (mut last_start, mut first_end) = (0, height + width);
    let mut pairs = Vec::new();
    for at in 0..up_to.len() {
        let (i, j) = (at / (width + 1), at % (width + 1));
        passed[i + j] += usize::from(up_to[at] + from[at] == best);
        if from[at] == best {
            last_start = last_start.max(i + j);
        }
        if up_to[at] == best {
            first_end = first_end.min(i + j);
        }
        if i < height && j < width {
            let agreement = agreement(i, j);
            if up_to[at] + agreement + from[at + width + 2] == best {
                passed[i + j + 1] += 1;
                pairs.extend((agreement > 0).then_some((i, j)));
            }
        }
    }
    let is_certain = |&(i, j): &(usize, usize)| {
        let distance = i + j + 1;
        // One length by itself can be chance. Beside another pair it is not.
        let is_beside = |p: &(usize, usize)| (p.0 + 1, p.1 + 1) == (i, j) || *p == (i + 1, j + 1);
        (passed[distance] == 1 && last_start < distance && distance < first_end)
            && (agreement(i, j) > 1 || pairs.iter().any(is_beside))
    };
    (best, pairs.iter().copied().filter(is_certain).collect())
}

/// An album that a Discogs set holds, or that a volume is part of.
#[derive(Debug, Default, Clone)]
pub struct SetAlbum {
    /// `m:<uuid>`
    pub key: String,
    pub title: String,
    /// What else says which version it is: its secondary types and comment.
    pub about: String,
    /// The track lists of its releases, official ones first.
    pub lists: Vec<Vec<Track>>,
}

/// What ties an album to a Discogs release that is no edition of it.
#[derive(Debug)]
pub struct SetLink {
    pub album: SetAlbum,
    /// The release is one volume of the album, and not a set with the album in it.
    pub is_volume: bool,
}

impl SetLink {
    /// `rel` as if it were an edition of the album: with the album's track list, and
    /// those of `rel`'s credits that are on tracks both have.
    ///
    /// A credit on a whole set is left out, since it does not say which record it is
    /// for. One on a whole volume is for all of its tracks if it is a studio credit,
    /// unless its role names one heading of the volume, as in `Other [Side One]`.
    /// The others are about that pressing, which is not the album's. Nor are the
    /// artists, or how it spells a name.
    ///
    /// `None` if the album's recordings are not found in one place of `rel`.
    pub fn edition(&self, rel: &ParsedDiscogsRelease) -> Option<ParsedDiscogsRelease> {
        let (list, track_at) = self.shared_tracks(rel)?;
        let positions = rel.tracks.iter().map(|t| normalise_position(&t.position));
        let positions: Vec<String> = positions.collect();
        let mut credits = Vec::new();
        for credit in &rel.credits {
            let (lines, role) = match credit.track_pos.as_str() {
                "" if self.is_volume && !names_heading(&credit.role, rel) => {
                    let role = roles_where(&credit.role, RoleClass::is_studio);
                    (track_at.keys().copied().collect(), role)
                }
                "" => continue,
                place => (named_lines(place, &positions), credit.role.clone()),
            };
            let on: BTreeSet<usize> = lines
                .iter()
                .filter_map(|l| track_at.get(l).copied())
                .collect();
            // A hub knows a track by its title, so tracks of one title share a credit.
            let shared = on.iter().filter(|&&t| {
                let mut twins =
                    (0..list.len()).filter(|&u| list[u].keys.first() == list[t].keys.first());
                twins.all(|u| on.contains(&u))
            });
            let track_pos: Vec<String> = shared.map(|t| format!("#{}", t + 1)).collect();
            if !track_pos.is_empty() && !role.is_empty() {
                credits.push(ParsedDiscogsCredit {
                    track_pos: track_pos.join(","),
                    role,
                    credited_as: String::new(),
                    ..credit.clone()
                });
            }
        }
        let tracks = (1..).zip(list).map(|(seq, track)| ParsedDiscogsTrack {
            seq,
            position: seq.to_string(),
            title: track.title.clone(),
            duration_ms: None,
        });
        Some(ParsedDiscogsRelease {
            release_id: rel.release_id,
            tracks: tracks.collect(),
            credits,
            ..ParsedDiscogsRelease::default()
        })
    }

    /// The album's track list, and which of its tracks the lines of `rel` are. The
    /// album's songs may be in a set twice, live and not, so it takes more than their
    /// titles: lengths that fit, or that nothing speaks for another version.
    fn shared_tracks(
        &self,
        rel: &ParsedDiscogsRelease,
    ) -> Option<(&[Track], HashMap<usize, usize>)> {
        let numbered: Vec<usize> = (0..rel.tracks.len())
            .filter(|&i| !rel.tracks[i].position.is_empty())
            .collect();
        let lines: Vec<Track> = numbered
            .iter()
            .map(|&i| &rel.tracks[i])
            .map(|t| Track::new(&t.title, t.duration_ms.unwrap_or(0)))
            .collect();

        let (list, (_, mut pairs)) = self.best_list(&lines)?;
        let whole = if self.is_volume {
            lines.len()
        } else {
            list.len()
        };
        let gap = |&(t, l): &(usize, usize)| {
            let (a, b) = (list[t].ms, lines[l].ms);
            (a > 0 && b > 0).then(|| a.abs_diff(b))
        };
        let mut gaps: Vec<u32> = pairs.iter().filter_map(gap).collect();
        gaps.sort_unstable();
        let middle = gaps.get(gaps.len() / 2).copied().unwrap_or_default();
        if pairs.len() * 5 < whole * 3 || middle > MAX_MIDDLE_GAP_MS {
            return None;
        }
        if gaps.len() * 2 >= pairs.len() && middle <= MAX_TRACK_DUR_DIFF_MS {
            pairs.retain(|pair| gap(pair).is_some());
        } else {
            let (first, last) = (numbered[pairs.first()?.1], numbered[pairs.last()?.1]);
            if pairs.len() * 5 < whole * 4 || !self.same_version(rel, first, last) {
                return None;
            }
            pairs.retain(|&(_, l)| {
                let has_key = |t: &&Track| t.keys.iter().any(|k| lines[l].keys.contains(k));
                lines.iter().filter(has_key).count() == 1
            });
        }
        let track_at = pairs.iter().map(|&(t, l)| (numbered[l], t)).collect();
        Some((list, track_at))
    }

    /// The album's track list that `lines` fit best, and their run on it. Volumes all
    /// go on the longest list, so that they can be put together.
    fn best_list(&self, lines: &[Track]) -> Option<(&[Track], Run)> {
        let lists = self.album.lists.iter();
        let open: Vec<&Vec<Track>> = if self.is_volume {
            lists.min_by_key(|l| Reverse(l.len())).into_iter().collect()
        } else {
            lists.collect()
        };
        open.into_iter()
            .map(|list| (list.as_slice(), align(list, lines)))
            .min_by_key(|(list, (score, pairs))| (Reverse(*score), list.len() - pairs.len()))
    }

    /// Whether both sides say that it is live, a demo and so on, or neither does. A
    /// set says it in every heading over these lines or, where none is, in its title.
    fn same_version(&self, rel: &ParsedDiscogsRelease, first: usize, last: usize) -> bool {
        let is_heading = |t: &&ParsedDiscogsTrack| t.position.is_empty();
        let over = rel.tracks[..first].iter().rfind(is_heading);
        let inside = rel.tracks[first..last].iter().filter(is_heading);
        let album = versions(&format!("{} {}", self.album.title, self.album.about));
        std::iter::once(over.map_or(&rel.title, |t| &t.title))
            .chain(inside.map(|t| &t.title))
            .all(|text| versions(text) == album)
    }
}

/// Whether a role says in brackets which heading of `rel` it is for.
fn names_heading(role: &str, rel: &ParsedDiscogsRelease) -> bool {
    let headings = rel.tracks.iter().filter(|t| t.position.is_empty());
    let headings: Vec<String> = headings.map(|t| normalise_title(Some(&t.title))).collect();
    split_discogs_role_text(role)
        .into_iter()
        .map(|(_, detail)| normalise_title(Some(detail)))
        .any(|detail| !detail.is_empty() && headings.contains(&detail))
}

/// The lines a place names for certain: by a position that one line has, by two for a
/// range, or by a disc. None at all if any piece of it is something else, such as a
/// bare `2` where the positions read `2-1`, or `#2`, which stands for a heading.
fn named_lines(place: &str, positions: &[String]) -> Vec<usize> {
    let line = |end: &str| {
        let end = normalise_position(end);
        let mut at = (0..positions.len()).filter(|&i| positions[i] == end);
        let only = at.next().filter(|_| at.next().is_none());
        only.filter(|_| !end.is_empty() && !end.starts_with('#'))
    };
    let range = |from: &str, to: &str| Some((line(from)?..=line(to)?).collect());
    let disc = |name: &str| -> Option<Vec<usize>> {
        let name = normalise_position(name);
        let number = name.strip_prefix("cd").or(name.strip_prefix("disc"))?;
        let is_on = |p: &&String| p.strip_prefix(number).is_some_and(|t| t.starts_with('-'));
        positions.iter().filter(is_on).map(|p| line(p)).collect()
    };
    // What is a position is nothing else, even if two lines have it. A credit written
    // under a track has that of the track, whatever it looks like.
    let is_position = |text: &str| positions.contains(&normalise_position(text));
    if is_position(place) {
        return line(place).into_iter().collect();
    }
    let lines = place.split(',').map(|piece| match split_on_to(piece)[..] {
        [only] if is_position(only) => line(only).map(|l| vec![l]),
        [only] => {
            let mut cuts = only.match_indices('-');
            let range = cuts.find_map(|(cut, _)| range(&only[..cut], &only[cut + 1..]));
            range.or_else(|| disc(only))
        }
        [from, to] => range(from, to),
        _ => None,
    });
    let lines: Option<Vec<_>> = lines.collect();
    lines.into_iter().flatten().flatten().collect()
}

/// The pieces of a Discogs role text whose class `keep` accepts.
pub fn roles_where(role: &str, keep: impl Fn(RoleClass) -> bool) -> String {
    let kept: Vec<String> = split_discogs_role_text(role)
        .into_iter()
        .filter(|(role, detail)| classify_discogs_role(role, detail).is_some_and(&keep))
        .map(|(role, detail)| match detail {
            "" => role.to_owned(),
            _ => format!("{role} [{detail}]"),
        })
        .collect();
    kept.join(", ")
}

/// The classes that an album's own parts have anyone in.
pub fn filled_classes(mb_p: Option<&MbPart>, dc_p: Option<&DiscogsPart>) -> HashSet<String> {
    let mut filled = HashSet::new();
    if let Some(mb_p) = mb_p {
        filled.extend(mb_p.c.keys().cloned());
        filled.extend(
            mb_p.r
                .iter()
                .flat_map(|(_, credits)| credits.keys().cloned()),
        );
    }
    if let Some(dc_p) = dc_p {
        filled.extend(dc_p.s.iter().flat_map(|sheet| sheet.keys().cloned()));
    }
    filled
}

/// Of the credits from sets and volumes (`true` in `set_rids`), keeps those in
/// classes not `filled`. A hub takes a class from Discogs or from MusicBrainz, so
/// credits on a few tracks would replace those the whole album has.
///
/// Editions share the ID that one of them has for a name. So a set may not bring an ID
/// under a name that stands for someone in the album's own editions: it could turn
/// them into another person.
///
/// The volumes' go together on one release, or each would be outvoted by the rest.
pub fn keep_set_credits(
    credits: &mut Vec<DiscogsCreditRow>,
    set_rids: &BTreeMap<String, bool>,
    filled: &HashSet<String>,
) {
    let own = credits
        .iter()
        .filter(|c| !set_rids.contains_key(&c.release_id));
    let own: HashSet<String> = own
        .map(|c| match c.artist_id.as_str() {
            "" => plain(&c.artist_name),
            id => id.to_owned(),
        })
        .collect();
    let mut volumes = set_rids.iter().filter(|(_, is_volume)| **is_volume);
    let first_volume = volumes.next().map(|(rid, _)| rid);
    credits.retain_mut(|c| {
        let Some(&is_volume) = set_rids.get(&c.release_id) else {
            return true;
        };
        if !c.artist_id.is_empty() && own.contains(&plain(&c.artist_name)) {
            return false;
        }
        c.role = roles_where(&c.role, |class| !filled.contains(class.code()));
        if is_volume && let Some(rid) = first_volume {
            c.release_id.clone_from(rid);
        }
        !c.role.is_empty()
    });
}

/// The albums that readers called part of a Discogs set or made of volumes, by the
/// release that was read. Other editions of a set may lack the album, or have other
/// recordings of its songs. So may the release as it is today, until it is read again.
/// A link by `--link-overrides` goes before a reader.
pub fn load_set_links(
    pg: &PgClient,
    verdicts: &LiveVerdicts,
    derived_links: &DerivedLinksMap,
) -> Result<HashMap<u32, Vec<SetLink>>, CompilerError> {
    let refusals = verdicts.with(Verdict::Refused);
    let sets: Vec<_> = refusals
        .filter(|(_, r)| r.ask.is_none() && (r.word == "holds" || r.word == "part"))
        .filter(|(_, r)| {
            let link = derived_links
                .mb_to_link
                .get(&format!("m:{}", r.card.rg_gid));
            link.is_none_or(|link| link.dc_id != r.card.entry)
        })
        .collect();
    let rg_ids: Vec<String> = sets.iter().map(|((id, _), _)| id.to_string()).collect();
    let mut albums: HashMap<i32, SetAlbum> = HashMap::new();
    let mut last_release = 0;
    pg.stream_copy(
        "set_credits.mb_albums",
        &format!(
            "SELECT rg.id, rg.gid::text, rg.name, \
                    concat_ws(' ', rg.comment, \
                              (SELECT string_agg(s.name, ' ') \
                               FROM mb.release_group_secondary_type_join j \
                               JOIN mb.release_group_secondary_type s ON s.id = j.secondary_type \
                               WHERE j.release_group = rg.id)), \
                    r.id, t.name, COALESCE(t.length, 0) \
             FROM mb.release_group rg \
             JOIN mb.release r ON r.release_group = rg.id \
             JOIN mb.medium m ON m.release = r.id \
             JOIN mb.track t ON t.medium = m.id AND NOT t.is_data_track \
             WHERE rg.id = ANY('{{{}}}'::int[]) \
             ORDER BY rg.id, r.status NULLS LAST, r.id, m.position, t.position",
            rg_ids.join(",")
        ),
        |row| {
            let album = albums.entry(row.req_i32(0, "set_album")?);
            let album = album.or_insert_with(|| SetAlbum {
                key: format!("m:{}", row.str_or_empty(1)),
                title: row.str_or_empty(2).to_owned(),
                about: row.str_or_empty(3).to_owned(),
                lists: Vec::new(),
            });
            let release = row.req_i32(4, "set_album")?;
            if release != last_release {
                album.lists.push(Vec::new());
                last_release = release;
            }
            if let Some(list) = album.lists.last_mut() {
                list.push(Track::new(row.str_or_empty(5), row.opt_u32(6).unwrap_or(0)));
            }
            Ok(())
        },
    )?;
    let mut out: HashMap<u32, Vec<SetLink>> = HashMap::new();
    for ((rg_id, _), ruling) in sets {
        if let Some(album) = albums.get(rg_id) {
            out.entry(ruling.card.dc_release)
                .or_default()
                .push(SetLink {
                    album: album.clone(),
                    is_volume: ruling.word == "part",
                });
        }
    }
    Ok(out)
}

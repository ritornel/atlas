use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::Arc;

use atlas_credits::{ArtistIdLinks, CrosswalkArtistRow, WikidataPair, is_canonical_decimal};
use atlas_format::dur_ds::{format_uuid_bytes, parse_uuid_bytes};
use atlas_format::registry::NamespaceId;
use serde::{Deserialize, Serialize};

use crate::builders::derived_links::DerivedLinksMap;
use crate::code_link_verdicts::{
    CodeLinkVerdicts, LiveVerdicts, Place, READ_BEFORE, Ruling, Tie, URL_STAYS, Verdict, cards,
    entry_key, split_entry,
};
use crate::code_links::{Card, RefusedCodeLinks};
use crate::error::CompilerError;
use crate::helpers::{is_eligible_standalone_release, role_text_has_classed_credit};
use crate::pg::PgClient;

/// Compact Wikidata pointer info for MusicBrainz / Discogs entities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WikidataInfo {
    pub qid: u32,
    pub p18: Option<String>,
    pub enwiki: Option<String>,
}

/// Exact M:N crosswalk and lone-release addressing telemetry.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrosswalkMnTelemetry {
    /// Distinct `in_dump` Discogs masters linked to `> 1` MB RG, refused links left out.
    pub masters_multi_rg: u64,
    /// Distinct `in_dump` Discogs masters embedded into `> 1` MB RG as canonical master.
    pub masters_embedded_multi_rg: u64,
    /// Distinct MB RGs routed a canonical M:N multi-RG Discogs master.
    #[serde(default)]
    pub mn_routed_rgs: u64,
    /// Distinct MB RGs that emitted a `dc_p` from a canonical M:N multi-RG Discogs master.
    #[serde(default)]
    pub mn_emitted_rgs: u64,
    /// Distinct MB RGs linked to `> 1` `in_dump` Discogs master, refused links left out.
    pub rgs_multi_master: u64,
    /// Release pairs refused because only a shared code links them (`code_links`).
    #[serde(default)]
    pub refused_code_pairs: u64,
    /// Albums and entries that a verdict covers today, "unclear" ones included.
    #[serde(default)]
    pub code_link_verdicts: u64,
    /// Pairs of releases whose verdict should be read again.
    #[serde(default)]
    pub code_link_verdicts_lapsed: u64,
    /// RG->master links by a URL on the album that readers refused.
    #[serde(default)]
    pub refused_url_masters: u64,
    /// RG->master links left with no release pair once those are refused.
    #[serde(default)]
    pub refused_code_masters: u64,
    /// Rows in `crosswalk.release_group_mb_discogs` with `NOT in_dump`.
    pub dangling_master_ids_absent_rows: u64,
    /// Distinct `discogs_master_id` values in `crosswalk.release_group_mb_discogs`
    /// with `NOT in_dump`.
    pub dangling_master_ids_absent_distinct: u64,
    /// Distinct Discogs lone releases (`master_id IS NULL`) linked to an MB RG.
    pub lone_releases_linked_to_rg: u64,
    /// Distinct MB RGs routed at least one crosswalk-linked lone release.
    #[serde(default)]
    pub lone_release_routed_rgs: u64,
    /// Distinct MB RGs where `DiscogsSelector::Releases` actually emitted a `dc_p`.
    #[serde(default)]
    pub lone_release_emitted_rgs: u64,
    /// Distinct MB RGs receiving a lone-release `DiscogsSelector::Releases` part.
    pub rgs_with_lone_release_selector: u64,
    /// Documented deterministic addressing rule for M:N and lone releases.
    pub unlinked_lone_releases_rule: String,
}

impl CrosswalkMnTelemetry {
    pub fn with_default_rule() -> Self {
        Self {
            unlinked_lone_releases_rule: concat!(
                "links resting on a shared code alone are refused unless read as right ",
                "(code_links); ",
                "RG->master picks single canonical master (by_url DESC, remaining release_pairs ",
                "DESC, master_id ASC); multi-RG masters embed dc_p in every linked RG; ",
                "crosswalk-linked lone releases group into DiscogsSelector::Releases(linked_rids) ",
                "on their MB RG; unlinked lone releases emit dr:<rid> when tc >= 4 or ",
                "has_classed_credit()."
            )
            .to_owned(),
            ..Self::default()
        }
    }
}

/// Bitmask of which shared lookup tables are required for the requested namespaces.
#[derive(Debug, Default, Clone, Copy)]
pub struct LookupNeeds {
    pub mb_vocabs: bool,
    pub rg_types: bool,
    pub areas: bool,
    pub crosswalk_rg: bool,
    pub crosswalk_rel: bool,
    pub crosswalk_artist: bool,
    pub mb_rel_to_rg_id: bool,
    pub mb_rel_gid_to_rg_gid: bool,
    pub mb_rg_id_to_gid: bool,
    pub mb_artist_id_to_gid: bool,
    pub wikidata: bool,
    pub standalone_classed_credits: bool,
}

impl LookupNeeds {
    pub fn for_namespaces(selected: &[NamespaceId]) -> Self {
        let mut needs = Self::default();
        let has = |ns: NamespaceId| selected.contains(&ns);

        let need_albums = has(NamespaceId::Albums);
        let need_people = has(NamespaceId::People);
        let need_redirects = has(NamespaceId::Redirects);
        let need_barcode = has(NamespaceId::IdBarcode);
        let need_title = has(NamespaceId::IdTitle);
        let need_mw = has(NamespaceId::Layer2Muziekweb);

        if need_albums || need_people {
            needs.mb_vocabs = true;
            needs.rg_types = true;
            needs.areas = true;
            needs.crosswalk_rg = true;
            needs.crosswalk_rel = true;
            needs.crosswalk_artist = true;
            needs.mb_rg_id_to_gid = true;
            needs.mb_artist_id_to_gid = true;
            needs.mb_rel_to_rg_id = true;
            needs.wikidata = true;
            needs.standalone_classed_credits = true;
        }
        if need_redirects {
            needs.crosswalk_rg = true;
            needs.crosswalk_rel = true;
            needs.crosswalk_artist = true;
            needs.mb_rel_to_rg_id = true;
            needs.mb_rg_id_to_gid = true;
            needs.wikidata = true;
            needs.standalone_classed_credits = true;
        }
        if need_barcode || need_title {
            needs.crosswalk_rg = true;
            needs.crosswalk_rel = true;
            needs.mb_rel_to_rg_id = true;
            needs.mb_rg_id_to_gid = true;
            needs.standalone_classed_credits = true;
        }
        if need_mw {
            needs.crosswalk_rg = true;
            needs.crosswalk_rel = true;
            needs.mb_rel_gid_to_rg_gid = true;
        }

        needs
    }
}

/// Shared lookup tables streamed once from PostgreSQL and optional Wikidata TSV.
#[derive(Debug, Default)]
pub struct SharedLookups {
    pub vocab_mb_attrs: BTreeMap<String, String>,
    pub attr_type_names: HashMap<u32, String>,
    pub vocab_mb_link_types: BTreeMap<String, String>,
    pub link_type_names: HashMap<u32, String>,
    pub rg_primary_types: HashMap<i32, String>,
    pub rg_secondary_types: HashMap<i32, String>,
    /// `mb.area.id -> mb.area.name`. The mirror provides `mb.area.name`
    /// without `mb.iso_3166_1`, so `person.ar` emits `area.name`.
    pub areas: HashMap<i32, String>,
    /// Primary MB RG UUID for each linked Discogs master (used for `redirects`,
    /// `id/title`, `id/barcode`, and `layer2/muziekweb`).
    pub dc_master_to_rg_gid: HashMap<u32, [u8; 16]>,
    /// ALL MB RG UUIDs for which `mid` is the canonical Discogs master
    /// (supports M:N multi-RG embedding of `dc_p`).
    pub dc_master_to_rg_gids: HashMap<u32, Vec<[u8; 16]>>,
    /// Single canonical Discogs master per MB RG (`by_url DESC, release_pairs DESC,
    /// discogs_master_id ASC`).
    pub mb_rg_id_to_dc_master: HashMap<i32, u32>,
    /// `(mb_release_group_id, discogs_master_id)` linked by more than a shared code.
    pub vouched_masters: HashSet<(i32, u32)>,
    /// The same for `(mb_release_id, discogs_release_id)`, kept only for Discogs
    /// releases that have a doubtful pair too.
    pub vouched_lone_pairs: Vec<(i32, u32)>,
    /// The links in use only because readers refused others, if no one has read them,
    /// and whether a URL links the two.
    took_over: BTreeMap<Place, (Card, bool)>,
    /// The releases that the crosswalk links to an album that is an edition of their
    /// master, if no one has read them, and whether by a URL.
    new_editions: BTreeMap<Place, (Card, bool)>,
    pub dc_rel_to_mb_rel_id: HashMap<u32, i32>,
    pub dc_rel_to_mb_rel_gid: HashMap<u32, [u8; 16]>,
    /// The albums with credits from a Discogs release by itself: its editions, then the
    /// one that the crosswalk links it to if it has no master, then those read as the
    /// same. Its redirect opens the first.
    pub lone_rel_rg_ids: HashMap<u32, Vec<i32>>,
    pub mb_rel_id_to_dc_rel: HashMap<i32, u32>,
    pub dc_artist_to_mb_gid: HashMap<u32, [u8; 16]>,
    pub mb_artist_id_to_dc_ids: HashMap<i32, Vec<u32>>,
    /// §13.6 artist ID links built from ALL `crosswalk.artist_mb_discogs` rows
    /// plus Wikidata `(mbid, dc_id)` pairs, shared across album builds via `Arc`.
    pub artist_id_links: Arc<ArtistIdLinks>,
    pub mb_rel_id_to_rg_id: HashMap<i32, i32>,
    pub mb_rel_gid_to_rg_gid: HashMap<[u8; 16], [u8; 16]>,
    pub mb_rg_id_to_gid: HashMap<i32, [u8; 16]>,
    pub mb_artist_id_to_gid: HashMap<i32, [u8; 16]>,
    pub wd_by_mb: HashMap<[u8; 16], WikidataInfo>,
    pub wd_by_dc: HashMap<u32, WikidataInfo>,
    /// Standalone (`master_id IS NULL`) Discogs release IDs with `track_count < 4`
    /// that carry at least one classed credit (`classify_discogs_role`).
    pub short_standalone_classed_rids: HashSet<u32>,
    pub refused_code_links: RefusedCodeLinks,
    pub verdicts: LiveVerdicts,
    pub crosswalk_mn: CrosswalkMnTelemetry,
}

/// Two linked releases.
struct ReleaseLink {
    rel_id: i32,
    rel_gid: [u8; 16],
    rg_id: i32,
    rid: u32,
    master_id: Option<u32>,
    by_url: bool,
    /// Nothing links the two but a "same".
    only_read: bool,
}

/// What an album gets from Discogs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Use {
    MasterCredits(u32),
    ReleaseCredits(u32),
    /// The address of a master or release opens the album.
    MasterAddress(u32),
    ReleaseAddress(u32),
}

/// An album and a master, best first for the album: its ID, whether only a "same"
/// links them, `by_url`, `release_pairs`, the master, the album's MBID.
type MasterLink = (i32, bool, Reverse<bool>, Reverse<u32>, u32, [u8; 16]);

impl SharedLookups {
    /// Stream all needed shared lookup tables from PG and optional Wikidata TSV.
    pub fn load(
        pg: &PgClient,
        needs: LookupNeeds,
        wikidata_tsv: Option<&Path>,
        verdicts: &CodeLinkVerdicts,
    ) -> Result<Self, CompilerError> {
        let mut out = Self {
            crosswalk_mn: CrosswalkMnTelemetry::with_default_rule(),
            ..Self::default()
        };

        if needs.mb_vocabs {
            pg.stream_copy(
                "mb.link_attribute_type",
                "SELECT id, name FROM mb.link_attribute_type ORDER BY id",
                |row| {
                    let id = row.req_u32(0, "mb.link_attribute_type")?;
                    let name = row.str_or_empty(1).to_owned();
                    out.vocab_mb_attrs.insert(id.to_string(), name.clone());
                    out.attr_type_names.insert(id, name);
                    Ok(())
                },
            )?;
            pg.stream_copy(
                "mb.link_type",
                "SELECT id, name FROM mb.link_type ORDER BY id",
                |row| {
                    let id = row.req_u32(0, "mb.link_type")?;
                    let name = row.str_or_empty(1).to_owned();
                    out.vocab_mb_link_types.insert(id.to_string(), name.clone());
                    out.link_type_names.insert(id, name);
                    Ok(())
                },
            )?;
        }

        if needs.rg_types {
            pg.stream_copy(
                "mb.release_group_primary_type",
                "SELECT id, name FROM mb.release_group_primary_type ORDER BY id",
                |row| {
                    let id = row.req_i32(0, "rg_primary_type")?;
                    out.rg_primary_types
                        .insert(id, row.str_or_empty(1).to_owned());
                    Ok(())
                },
            )?;
            pg.stream_copy(
                "mb.release_group_secondary_type",
                "SELECT id, name FROM mb.release_group_secondary_type ORDER BY id",
                |row| {
                    let id = row.req_i32(0, "rg_secondary_type")?;
                    out.rg_secondary_types
                        .insert(id, row.str_or_empty(1).to_owned());
                    Ok(())
                },
            )?;
        }

        if needs.areas {
            pg.stream_copy(
                "mb.area",
                "SELECT id, name FROM mb.area ORDER BY id",
                |row| {
                    let id = row.req_i32(0, "mb.area")?;
                    let name = row.str_or_empty(1);
                    if !name.is_empty() {
                        out.areas.insert(id, name.to_owned());
                    }
                    Ok(())
                },
            )?;
        }

        if needs.crosswalk_rg || needs.crosswalk_rel {
            out.verdicts = verdicts.resolve(pg)?;
            out.refused_code_links = RefusedCodeLinks::load(pg, &out.verdicts)?;
        }

        let mut releases: Vec<ReleaseLink> = Vec::new();
        let mut new_editions = BTreeMap::new();
        if needs.crosswalk_rel {
            pg.stream_copy(
                "crosswalk.release_mb_discogs",
                "SELECT x.mb_release_id, x.mb_release_gid::text, x.discogs_release_id, \
                        r.release_group, d.master_id, x.by_url \
                 FROM crosswalk.release_mb_discogs x \
                 JOIN mb.release r ON r.id = x.mb_release_id \
                 JOIN discogs.release d ON d.id = x.discogs_release_id \
                 WHERE x.in_dump \
                 ORDER BY x.by_url DESC, x.by_barcode DESC, x.mb_release_id, \
                          x.discogs_release_id",
                |row| {
                    let rel_id = row.req_i32(0, "xwalk_rel")?;
                    let rel_gid_str = row.req_str(1, "xwalk_rel")?;
                    let dc_rid = row.req_u32(2, "xwalk_rel")?;
                    let rg_id = row.req_i32(3, "xwalk_rel")?;
                    let master_id = row.opt_u32(4).filter(|&mid| mid > 0);
                    let by_url = row.opt_bool(5).unwrap_or(false);
                    let entry = out.verdicts.read_entry(rg_id, dc_rid, master_id);
                    out.verdicts.has_link(rg_id, entry, by_url);
                    let own = entry_key(None, dc_rid);
                    let is_unread = out.verdicts.on(rg_id, own.clone()) == Verdict::Open;
                    if is_unread && out.verdicts.is_split(rg_id, entry_key(master_id, dc_rid)) {
                        let tie = Tie::Releases(rel_gid_str.to_ascii_lowercase(), dc_rid);
                        new_editions.entry((rg_id, own)).or_insert((tie, by_url));
                    }
                    let is_edition = out.verdicts.is_edition(rg_id, dc_rid);
                    let master_id = master_id.filter(|_| !is_edition);
                    if out.refused_code_links.vouches_for_lone(rel_id, dc_rid) {
                        out.vouched_lone_pairs.push((rel_id, dc_rid));
                    }
                    if out.refused_code_links.refuses_release(rel_id, dc_rid) {
                        return Ok(());
                    }
                    if let Ok(rel_gid) = parse_uuid_bytes(&rel_gid_str.to_ascii_lowercase()) {
                        releases.push(ReleaseLink {
                            rel_id,
                            rel_gid,
                            rg_id,
                            rid: dc_rid,
                            master_id,
                            by_url,
                            only_read: false,
                        });
                    }
                    Ok(())
                },
            )?;
        }

        let mut masters: Vec<MasterLink> = Vec::new();
        if needs.crosswalk_rg {
            let mut absent_mids: HashSet<u32> = HashSet::new();

            pg.stream_copy(
                "crosswalk.release_group_mb_discogs",
                "SELECT mb_release_group_id, mb_release_group_gid::text, discogs_master_id, \
                        COALESCE(by_url, false), COALESCE(release_pairs, 0), \
                        COALESCE(in_dump, false) \
                 FROM crosswalk.release_group_mb_discogs",
                |row| {
                    let rg_id = row.req_i32(0, "xwalk_rg")?;
                    let rg_gid_str = row.req_str(1, "xwalk_rg")?;
                    let mid = row.req_u32(2, "xwalk_rg")?;
                    let by_url = row.opt_bool(3).unwrap_or(false);
                    let release_pairs = row.opt_u32(4).unwrap_or(0);
                    let in_dump = row.opt_bool(5).unwrap_or(false);

                    if !in_dump {
                        out.crosswalk_mn.dangling_master_ids_absent_rows += 1;
                        absent_mids.insert(mid);
                        return Ok(());
                    }

                    let entry = entry_key(Some(mid), 0);
                    out.verdicts.has_link(rg_id, entry, by_url);
                    let vouched =
                        out.refused_code_links
                            .master_is_vouched(rg_id, mid, release_pairs);
                    if by_url || vouched {
                        out.vouched_masters.insert((rg_id, mid));
                    }
                    let release_pairs =
                        out.refused_code_links
                            .surviving_pairs(rg_id, mid, release_pairs);
                    if !by_url && release_pairs == 0 {
                        out.crosswalk_mn.refused_code_masters += 1;
                        return Ok(());
                    }

                    let Ok(rg_gid) = parse_uuid_bytes(&rg_gid_str.to_ascii_lowercase()) else {
                        return Ok(());
                    };
                    let (by_url, pairs) = (Reverse(by_url), Reverse(release_pairs));
                    masters.push((rg_id, false, by_url, pairs, mid, rg_gid));
                    Ok(())
                },
            )?;
            out.crosswalk_mn.dangling_master_ids_absent_distinct = absent_mids.len() as u64;
        }

        // What only a reader linked comes after the crosswalk.
        for (&(rg_id, ref entry), same) in out.verdicts.with(Verdict::Same) {
            let gid = |s: &str| parse_uuid_bytes(s).unwrap_or_default();
            match split_entry(entry) {
                Some((Some(mid), _)) => {
                    let rg_gid = gid(&same.card.rg_gid);
                    masters.push((rg_id, true, Reverse(false), Reverse(0), mid, rg_gid));
                }
                _ => releases.push(ReleaseLink {
                    rel_id: same.mb_release_id,
                    rel_gid: gid(&same.card.mb_release),
                    rg_id,
                    rid: same.card.dc_release,
                    master_id: None,
                    by_url: false,
                    only_read: true,
                }),
            }
        }
        masters.sort_unstable();
        // A "same" is about the master. Which album one of its releases opens is better
        // told by a pair that holds by itself.
        releases.sort_by_key(|l| {
            l.master_id.is_some() && out.refused_code_links.only_read(l.rel_id, l.rid)
        });
        // They are read by themselves, and not as their masters.
        out.new_editions = cards(pg, new_editions)?;
        for ((_, own), (card, _)) in &mut out.new_editions {
            card.entry.clone_from(own);
        }
        let unrefused = out.route(&releases, &masters, false);
        let mut in_use = out.route(&releases, &masters, true);
        while out.settle_refusals() {
            in_use = out.route(&releases, &masters, true);
        }
        in_use.retain(|used| !unrefused.contains(used));
        out.took_over = out.unread(pg, &in_use, &releases, &masters)?;
        out.refused_code_links.add_read(&out.verdicts);
        out.crosswalk_mn.refused_code_pairs = out.refused_code_links.len();
        out.count_links(&masters);

        let mut xwalk_artist_rows: Vec<CrosswalkArtistRow> = Vec::new();
        if needs.crosswalk_artist {
            pg.stream_copy(
                "crosswalk.artist_mb_discogs",
                "SELECT mb_artist_id, mb_artist_gid::text, discogs_artist_id \
                 FROM crosswalk.artist_mb_discogs \
                 ORDER BY mb_artist_id, discogs_artist_id",
                |row| {
                    let _aid = row.req_i32(0, "xwalk_artist")?;
                    let agid_str = row.req_str(1, "xwalk_artist")?.to_ascii_lowercase();
                    let dcid_raw = row.req_str(2, "xwalk_artist")?.trim();
                    if is_canonical_decimal(dcid_raw)
                        && let Ok(dcid) = dcid_raw.parse::<u32>()
                        && dcid > 0
                        && parse_uuid_bytes(&agid_str).is_ok()
                    {
                        xwalk_artist_rows.push(CrosswalkArtistRow {
                            discogs_artist_id: dcid_raw.to_owned(),
                            mb_artist_gid: agid_str,
                        });
                    }
                    Ok(())
                },
            )?;
        }

        if needs.mb_rg_id_to_gid {
            pg.stream_copy(
                "mb.release_group_gids",
                "SELECT id, gid::text FROM mb.release_group",
                |row| {
                    let id = row.req_i32(0, "mb.release_group")?;
                    let gid_s = row.req_str(1, "mb.release_group")?;
                    if let Ok(gid) = parse_uuid_bytes(&gid_s.to_ascii_lowercase()) {
                        out.mb_rg_id_to_gid.insert(id, gid);
                    }
                    Ok(())
                },
            )?;
        }

        if needs.mb_artist_id_to_gid {
            pg.stream_copy(
                "mb.artist_gids",
                "SELECT id, gid::text FROM mb.artist",
                |row| {
                    let id = row.req_i32(0, "mb.artist")?;
                    let gid_s = row.req_str(1, "mb.artist")?;
                    if let Ok(gid) = parse_uuid_bytes(&gid_s.to_ascii_lowercase()) {
                        out.mb_artist_id_to_gid.insert(id, gid);
                    }
                    Ok(())
                },
            )?;
        }

        if needs.mb_rel_to_rg_id || needs.mb_rel_gid_to_rg_gid {
            if needs.mb_rel_gid_to_rg_gid {
                pg.stream_copy(
                    "mb.release_to_rg_gids",
                    "SELECT r.id, r.release_group, r.gid::text, rg.gid::text \
                     FROM mb.release r \
                     JOIN mb.release_group rg ON rg.id = r.release_group",
                    |row| {
                        let rel_id = row.req_i32(0, "mb.release")?;
                        let rg_id = row.req_i32(1, "mb.release")?;
                        let rel_gid_s = row.req_str(2, "mb.release")?;
                        let rg_gid_s = row.req_str(3, "mb.release")?;
                        if needs.mb_rel_to_rg_id {
                            out.mb_rel_id_to_rg_id.insert(rel_id, rg_id);
                        }
                        if let (Ok(rel_gid), Ok(rg_gid)) = (
                            parse_uuid_bytes(&rel_gid_s.to_ascii_lowercase()),
                            parse_uuid_bytes(&rg_gid_s.to_ascii_lowercase()),
                        ) {
                            out.mb_rel_gid_to_rg_gid.insert(rel_gid, rg_gid);
                        }
                        Ok(())
                    },
                )?;
            } else {
                pg.stream_copy(
                    "mb.release_to_rg_id",
                    "SELECT id, release_group FROM mb.release",
                    |row| {
                        let rel_id = row.req_i32(0, "mb.release")?;
                        let rg_id = row.req_i32(1, "mb.release")?;
                        out.mb_rel_id_to_rg_id.insert(rel_id, rg_id);
                        Ok(())
                    },
                )?;
            }
        }

        let mut wd_pairs: Vec<WikidataPair> = Vec::new();
        if needs.wikidata
            && let Some(tsv_path) = wikidata_tsv
        {
            load_wikidata_tsv_with_pairs(
                tsv_path,
                &mut out.wd_by_mb,
                &mut out.wd_by_dc,
                &mut wd_pairs,
            )?;
        }

        if !xwalk_artist_rows.is_empty() || !wd_pairs.is_empty() {
            out.set_artist_identity_links(&xwalk_artist_rows, &wd_pairs)?;
        }

        if needs.standalone_classed_credits {
            pg.stream_copy(
                "discogs.short_standalone_classed_credits",
                "SELECT c.release_id, COALESCE(c.role, '') \
                 FROM discogs.release r \
                 JOIN discogs.release_credit c ON c.release_id = r.id \
                 WHERE r.master_id IS NULL AND COALESCE(r.track_count, 0) < 4",
                |row| {
                    let rid = row.req_u32(0, "short_standalone_classed")?;
                    if !out.short_standalone_classed_rids.contains(&rid)
                        && role_text_has_classed_credit(row.str_or_empty(1))
                    {
                        out.short_standalone_classed_rids.insert(rid);
                    }
                    Ok(())
                },
            )?;
        }

        Ok(out)
    }

    /// Settles where each album has its credits from and which album each Discogs
    /// entry opens, without the links that readers refuse, or as if they refused none.
    /// Returns the links that this rests on.
    fn route(
        &mut self,
        releases: &[ReleaseLink],
        masters: &[MasterLink],
        with_refusals: bool,
    ) -> HashSet<(i32, Use)> {
        self.dc_rel_to_mb_rel_id.clear();
        self.dc_rel_to_mb_rel_gid.clear();
        self.mb_rel_id_to_dc_rel.clear();
        self.lone_rel_rg_ids.clear();
        self.mb_rg_id_to_dc_master.clear();
        self.dc_master_to_rg_gids.clear();
        self.dc_master_to_rg_gid.clear();
        let refuses =
            |rg_id, entry| with_refusals && self.verdicts.on(rg_id, entry) == Verdict::Refused;
        let mut in_use = HashSet::new();

        // Albums that the crosswalk links to a release without a master, and the releases
        // that have such an album.
        let mut lone_rgs: HashSet<i32> = HashSet::new();
        let mut has_album: HashSet<u32> = HashSet::new();
        // A release opens the album that has it as an edition before all others. Its link
        // comes up again in the crosswalk's order, which tells who else has the release.
        let is_edition = |l: &&ReleaseLink| self.verdicts.is_edition(l.rg_id, l.rid);
        let editions = releases.iter().filter(is_edition).map(|l| (l, true));
        for (l, is_edition) in editions.chain(releases.iter().map(|l| (l, false))) {
            if refuses(l.rg_id, entry_key(l.master_id, l.rid)) {
                continue;
            }
            if l.master_id.is_none() {
                let may_have = l.only_read || is_edition || has_album.insert(l.rid);
                // Beside its editions an album has only what was read as the same.
                let is_read = self.verdicts.on(l.rg_id, entry_key(None, l.rid)) == Verdict::Same;
                if may_have && (is_read || !self.verdicts.has_edition.contains(&l.rg_id)) {
                    let rgs = self.lone_rel_rg_ids.entry(l.rid).or_default();
                    if !rgs.contains(&l.rg_id) {
                        rgs.push(l.rg_id);
                        lone_rgs.extend((!l.only_read).then_some(l.rg_id));
                    }
                }
            }
            self.dc_rel_to_mb_rel_id.entry(l.rid).or_insert_with(|| {
                in_use.insert((l.rg_id, Use::ReleaseAddress(l.rid)));
                l.rel_id
            });
            self.dc_rel_to_mb_rel_gid.entry(l.rid).or_insert(l.rel_gid);
            if !l.only_read {
                self.mb_rel_id_to_dc_rel.entry(l.rel_id).or_insert(l.rid);
            }
        }

        // Primary RG selection per master, best first.
        let mut primary_rg_rank = HashMap::new();
        for &(rg_id, only_read, by_url, release_pairs, mid, rg_gid) in masters {
            if refuses(rg_id, entry_key(Some(mid), 0)) {
                continue;
            }
            // Canonical master per RG: crosswalk > URL link > release_pairs > lowest
            // master_id. An album with a crosswalk release and no crosswalk master
            // has its credits from that release, and one with an edition from that.
            let mut is_canonical = false;
            let has_release = only_read && lone_rgs.contains(&rg_id);
            if !has_release && !self.verdicts.has_edition.contains(&rg_id) {
                self.mb_rg_id_to_dc_master.entry(rg_id).or_insert_with(|| {
                    is_canonical = true;
                    mid
                });
            }
            if is_canonical {
                in_use.insert((rg_id, Use::MasterCredits(mid)));
                let rg_gids = self.dc_master_to_rg_gids.entry(mid).or_default();
                rg_gids.push(rg_gid);
            }

            // Primary RG for `dm:<mid>` redirects / title / barcode: crosswalk first,
            // then canonical, then by_url, then release_pairs, then lowest rg_id.
            let rank = (only_read, !is_canonical, by_url, release_pairs, rg_id);
            if primary_rg_rank.get(&mid).is_none_or(|best| rank < *best) {
                primary_rg_rank.insert(mid, rank);
                self.dc_master_to_rg_gid.insert(mid, rg_gid);
            }
        }
        for rgs in self.dc_master_to_rg_gids.values_mut() {
            rgs.sort_unstable();
            rgs.dedup();
        }
        let opened = primary_rg_rank.iter();
        in_use.extend(opened.map(|(&mid, r)| (r.4, Use::MasterAddress(mid))));
        // An album with a master has its credits from there alone.
        for (&rid, rg_ids) in &self.lone_rel_rg_ids {
            let rg_ids = rg_ids
                .iter()
                .filter(|id| !self.mb_rg_id_to_dc_master.contains_key(id));
            in_use.extend(rg_ids.map(|&rg_id| (rg_id, Use::ReleaseCredits(rid))));
        }
        in_use
    }

    /// Cards for those of the links that no one has read, and whether a URL links the
    /// two.
    fn unread(
        &self,
        pg: &PgClient,
        in_use: &HashSet<(i32, Use)>,
        releases: &[ReleaseLink],
        masters: &[MasterLink],
    ) -> Result<BTreeMap<Place, (Card, bool)>, CompilerError> {
        let mut ties: BTreeMap<Place, (Tie, bool)> = BTreeMap::new();
        let place = |rg_id, master_id, rid, uses: [Use; 2]| {
            let place = (rg_id, entry_key(master_id, rid));
            let is_read = self.verdicts.by_place.contains_key(&place);
            let is_used = uses.into_iter().any(|u| in_use.contains(&(rg_id, u)));
            (is_used && !is_read).then_some(place)
        };
        for &(rg_id, .., mid, rg_gid) in masters {
            let uses = [Use::MasterCredits(mid), Use::MasterAddress(mid)];
            if let Some(place) = place(rg_id, Some(mid), 0, uses) {
                let tie = Tie::Parents(format_uuid_bytes(&rg_gid), mid);
                ties.insert(place, (tie, false));
            }
        }
        // Two releases that the crosswalk ties together say more: those whose own link is
        // new most of all, and then the first ones.
        for is_own in [false, true] {
            for l in releases.iter().rev() {
                let uses = [Use::ReleaseCredits(l.rid), Use::ReleaseAddress(l.rid)];
                let of_master = (l.rg_id, entry_key(l.master_id, l.rid));
                let place = match is_own {
                    true => place(l.rg_id, l.master_id, l.rid, uses),
                    false => ties.contains_key(&of_master).then_some(of_master),
                };
                if let Some(place) = place {
                    let tie = Tie::Releases(format_uuid_bytes(&l.rel_gid), l.rid);
                    ties.insert(place, (tie, false));
                }
            }
        }
        // A URL between any of their records links the two.
        let urls = masters.iter().filter(|m| m.2.0);
        let urls = urls.map(|m| (m.0, Some(m.4), 0));
        let release_urls = releases.iter().filter(|l| l.by_url);
        let release_urls = release_urls.map(|l| (l.rg_id, l.master_id, l.rid));
        for (rg_id, master_id, rid) in urls.chain(release_urls) {
            if let Some(tie) = ties.get_mut(&(rg_id, entry_key(master_id, rid))) {
                tie.1 = true;
            }
        }
        cards(pg, ties)
    }

    /// Whether an album has its credits from an entry, or that entry opens it.
    fn reaches(&self, rg_id: i32, rg_gid: &str, entry: &str) -> bool {
        let master = self.mb_rg_id_to_dc_master.get(&rg_id);
        match split_entry(entry) {
            Some((Some(mid), _)) => {
                let opens = self.dc_master_to_rg_gid.get(&mid);
                master == Some(&mid) || opens.is_some_and(|g| format_uuid_bytes(g) == rg_gid)
            }
            Some((None, rid)) => self.lone_rel_rg_ids.get(&rid).is_some_and(|rgs| {
                rgs.first() == Some(&rg_id) || (master.is_none() && rgs.contains(&rg_id))
            }),
            None => false,
        }
    }

    /// Settles which refusals stand: of a link without a URL, each that is as it was
    /// read. Any other needs a better match on one side: the entry is surely another
    /// album, or the album was read as another entry, and that reaches it. If there is
    /// a URL, readers of two vendors must have refused it. Else the refusal is lifted,
    /// and the link stays. Whatever does not stand on a refusal as it was read is
    /// listed.
    fn settle_refusals(&mut self) -> bool {
        let same = || self.verdicts.with(Verdict::Same);
        let sure = same().filter(|(_, r)| r.is_sure);
        let has_its_album: HashSet<&String> = sure.map(|((_, e), _)| e).collect();
        let reached = same().filter(|((rg_id, e), r)| self.reaches(*rg_id, &r.card.rg_gid, e));
        let has_its_entry: HashSet<i32> = reached.map(|((rg_id, _), _)| *rg_id).collect();
        let mut old = Vec::new();
        for (place @ (rg_id, entry), r) in self.verdicts.with(Verdict::Refused) {
            let has_better = has_its_album.contains(entry) || has_its_entry.contains(rg_id);
            // What it stands on, if anything, and whether that is as it was read.
            let stands = match r.ask {
                _ if r.by_url => r.by_two.filter(|_| has_better),
                None => Some(true),
                Some(_) => has_better.then_some(false),
            };
            if stands != Some(true) {
                old.push((place.clone(), r.by_url, stands.is_none()));
            }
        }
        // Links by URL first. Where they lead can change what the others stand on.
        if old
            .iter()
            .any(|(_, by_url, is_lifted)| *by_url && *is_lifted)
        {
            old.retain(|(_, by_url, _)| *by_url);
        }
        for (place, _, is_lifted) in &old {
            if let Some(ruling) = self.verdicts.by_place.get_mut(place) {
                let why = if *is_lifted { URL_STAYS } else { READ_BEFORE };
                ruling.ask.get_or_insert(why);
                if *is_lifted {
                    ruling.verdict = Verdict::Open;
                }
            }
        }
        old.iter().any(|(.., is_lifted)| *is_lifted)
    }

    fn count_links(&mut self, masters: &[MasterLink]) {
        let mut rg_masters: HashMap<i32, HashSet<u32>> = HashMap::new();
        let mut master_rgs: HashMap<u32, HashSet<i32>> = HashMap::new();
        let mn = &mut self.crosswalk_mn;
        for &(rg_id, _, Reverse(by_url), _, mid, _) in masters {
            if self.verdicts.on(rg_id, entry_key(Some(mid), 0)) == Verdict::Refused {
                mn.refused_url_masters += u64::from(by_url);
                mn.refused_code_masters += u64::from(!by_url);
                continue;
            }
            rg_masters.entry(rg_id).or_default().insert(mid);
            master_rgs.entry(mid).or_default().insert(rg_id);
        }
        mn.rgs_multi_master = rg_masters.values().filter(|s| s.len() > 1).count() as u64;
        mn.masters_multi_rg = master_rgs.values().filter(|s| s.len() > 1).count() as u64;
        let embedded = self.dc_master_to_rg_gids.values().filter(|v| v.len() > 1);
        mn.masters_embedded_multi_rg = embedded.clone().count() as u64;
        mn.mn_routed_rgs = embedded.map(|v| v.len() as u64).sum();
        let rulings = self.verdicts.by_place.values();
        mn.code_link_verdicts = rulings
            .clone()
            .filter(|r| r.verdict != Verdict::Open)
            .count() as u64;
        mn.code_link_verdicts_lapsed = rulings.filter(|r| r.ask.is_some()).count() as u64;
    }

    /// Populate `artist_id_links` and derive the ambiguity-aware
    /// `dc_artist_to_mb_gid` / `mb_artist_id_to_dc_ids` maps strictly from
    /// §13.6 `ArtistIdLinks` (crosswalk wins even when ambiguous; Wikidata
    /// fallback applies only when crosswalk has no entry; ambiguous Discogs
    /// artists stay `da:<id>` everywhere).
    pub fn set_artist_identity_links(
        &mut self,
        crosswalk_rows: &[CrosswalkArtistRow],
        wikidata_pairs: &[WikidataPair],
    ) -> Result<(), CompilerError> {
        let links = ArtistIdLinks::from_rows(crosswalk_rows, wikidata_pairs)
            .map_err(|e| CompilerError::InvalidArgs(format!("artist_id_links: {e}")))?;

        let mut candidate_dc_ids: HashSet<u32> = HashSet::new();
        for row in crosswalk_rows {
            if is_canonical_decimal(&row.discogs_artist_id)
                && let Ok(dc_id) = row.discogs_artist_id.parse::<u32>()
                && dc_id > 0
            {
                candidate_dc_ids.insert(dc_id);
            }
        }
        for WikidataPair(_, dc_raw) in wikidata_pairs {
            if is_canonical_decimal(dc_raw)
                && let Ok(dc_id) = dc_raw.parse::<u32>()
                && dc_id > 0
            {
                candidate_dc_ids.insert(dc_id);
            }
        }

        self.dc_artist_to_mb_gid.clear();
        for dc_id in candidate_dc_ids {
            let dc_str = dc_id.to_string();
            let joined = links.id_join(&dc_str);
            if joined != dc_str
                && let Ok(mb_bytes) = parse_uuid_bytes(joined)
            {
                self.dc_artist_to_mb_gid.insert(dc_id, mb_bytes);
            }
        }

        self.mb_artist_id_to_dc_ids.clear();
        if !self.mb_artist_id_to_gid.is_empty() {
            let gid_to_aid: HashMap<[u8; 16], i32> = self
                .mb_artist_id_to_gid
                .iter()
                .map(|(&aid, &gid)| (gid, aid))
                .collect();
            for (&dc_id, &mb_gid) in &self.dc_artist_to_mb_gid {
                if let Some(&aid) = gid_to_aid.get(&mb_gid) {
                    self.mb_artist_id_to_dc_ids
                        .entry(aid)
                        .or_default()
                        .push(dc_id);
                }
            }
            for ids in self.mb_artist_id_to_dc_ids.values_mut() {
                ids.sort_unstable();
                ids.dedup();
            }
        }

        self.artist_id_links = Arc::new(links);
        Ok(())
    }

    /// Resolve a Discogs artist ID to its unambiguous MusicBrainz artist UUID
    /// via the shared §13.6 ambiguity-aware artist identity map.
    #[inline]
    pub fn resolve_discogs_artist_mb_gid(&self, dc_id: u32) -> Option<[u8; 16]> {
        self.dc_artist_to_mb_gid.get(&dc_id).copied()
    }

    /// Format the canonical Atlas person key (`"a:<mbid>"` or `"da:<id>"`) for
    /// a Discogs artist ID via the shared ambiguity-aware artist identity map.
    pub fn discogs_artist_person_key(&self, dc_id: u32) -> String {
        if let Some(mb_b) = self.resolve_discogs_artist_mb_gid(dc_id) {
            format!("a:{}", format_uuid_bytes(&mb_b))
        } else {
            format!("da:{dc_id}")
        }
    }

    /// Canonical standalone Discogs release eligibility check (`master_id IS NULL`)
    /// reusing `is_eligible_standalone_release`.
    #[inline]
    pub fn is_eligible_standalone(&self, rid: u32, track_count: u32) -> bool {
        is_eligible_standalone_release(
            track_count,
            self.short_standalone_classed_rids.contains(&rid),
        )
    }

    /// The code-only links still to be read (`RefusedCodeLinks::to_read_tsv`).
    /// Albums that `derived` links count as linked.
    pub fn code_links_to_read(&self, derived: &DerivedLinksMap) -> String {
        let rg_of = |rel: &i32| self.mb_rel_id_to_rg_id.get(rel).copied();
        let lone: HashSet<i32> = self
            .dc_rel_to_mb_rel_id
            .values()
            .filter_map(rg_of)
            .chain(self.lone_rel_rg_ids.values().flatten().copied())
            .collect();
        let vouched_lone: HashSet<(i32, u32)> = self
            .vouched_lone_pairs
            .iter()
            .filter_map(|(rel, rid)| Some((rg_of(rel)?, *rid)))
            .collect();
        let has_master = |rg_id: i32| self.mb_rg_id_to_dc_master.contains_key(&rg_id);
        let is_derived = |rg_id: i32| {
            self.mb_rg_id_to_gid.get(&rg_id).is_some_and(|gid| {
                let key = format!("m:{}", format_uuid_bytes(gid));
                derived.mb_to_link.contains_key(&key)
            })
        };
        // What was read before is listed as that, unless it no longer reaches the album.
        let rulings = || self.verdicts.by_place.iter();
        let ask = |place: &Place, r: &Ruling| {
            let reaches = || self.reaches(place.0, &r.card.rg_gid, &place.1);
            let is_held = r.is_linked && r.verdict == Verdict::Refused;
            r.ask.filter(|_| r.by_url || is_held || reaches())
        };
        let read_again = rulings().filter(|(place, r)| ask(place, r).is_some());
        let read_again: HashSet<&Place> = read_again.map(|(place, _)| place).collect();
        let mut out = self.refused_code_links.to_read_tsv(
            |place| {
                let vouched = match split_entry(&place.1) {
                    Some((Some(mid), _)) => self.vouched_masters.contains(&(place.0, mid)),
                    Some((None, rid)) => vouched_lone.contains(&(place.0, rid)),
                    None => false,
                };
                let refused = self.verdicts.on(place.0, place.1.clone()) == Verdict::Refused;
                vouched
                    || refused
                    || read_again.contains(place)
                    || self.took_over.contains_key(place)
            },
            has_master,
            |rg_id| has_master(rg_id) || lone.contains(&rg_id) || is_derived(rg_id),
        );
        for (card, by_url) in self.took_over.values() {
            out += &card.line(if *by_url { "url" } else { "" }, "took over");
        }
        let by_url = rulings().filter(|(place, r)| r.by_url && ask(place, r).is_some());
        let by_url: HashSet<i32> = by_url.map(|(place, _)| place.0).collect();
        for (place, r) in rulings() {
            // A link by URL may go for a better one, so a reader needs to see that too.
            let beside = r.verdict == Verdict::Same && by_url.contains(&place.0);
            if let Some(why) = ask(place, r).or(beside.then_some("read as the album")) {
                out += &r.card.line(if r.by_url { "url" } else { "" }, why);
            }
        }
        let new_editions = self.new_editions.iter();
        for (_, (card, by_url)) in new_editions.filter(|e| !read_again.contains(e.0)) {
            out += &card.line(if *by_url { "url" } else { "" }, "new edition");
        }
        out
    }

    /// The MBIDs of `lone_rel_rg_ids` but for `edition_rg_gids`.
    pub fn lone_rel_rg_gids(&self, dc_rel_id: u32) -> Vec<[u8; 16]> {
        self.albums_of_release(dc_rel_id, false)
    }

    /// The MBIDs of the albums that have this release as an edition.
    pub fn edition_rg_gids(&self, dc_rel_id: u32) -> Vec<[u8; 16]> {
        self.albums_of_release(dc_rel_id, true)
    }

    fn albums_of_release(&self, dc_rel_id: u32, is_edition: bool) -> Vec<[u8; 16]> {
        let rg_ids = self.lone_rel_rg_ids.get(&dc_rel_id).into_iter().flatten();
        rg_ids
            .filter(|&&id| self.verdicts.is_edition(id, dc_rel_id) == is_edition)
            .filter_map(|id| self.mb_rg_id_to_gid.get(id).copied())
            .collect()
    }

    /// Resolve a Discogs release ID to its linked MusicBrainz release-group integer ID, if any.
    pub fn dc_rel_to_rg_id(&self, dc_rel_id: u32) -> Option<i32> {
        let mb_rel_id = self.dc_rel_to_mb_rel_id.get(&dc_rel_id)?;
        self.mb_rel_id_to_rg_id.get(mb_rel_id).copied()
    }

    /// Resolve a Discogs release ID to its linked MusicBrainz release-group UUID bytes, if any.
    pub fn dc_rel_to_rg_gid(&self, dc_rel_id: u32) -> Option<[u8; 16]> {
        if let Some(mb_rel_id) = self.dc_rel_to_mb_rel_id.get(&dc_rel_id)
            && let Some(rg_id) = self.mb_rel_id_to_rg_id.get(mb_rel_id)
            && let Some(rg_gid) = self.mb_rg_id_to_gid.get(rg_id)
        {
            return Some(*rg_gid);
        }
        if let Some(mb_rel_gid) = self.dc_rel_to_mb_rel_gid.get(&dc_rel_id)
            && let Some(rg_gid) = self.mb_rel_gid_to_rg_gid.get(mb_rel_gid)
        {
            return Some(*rg_gid);
        }
        None
    }
}

/// Parse `wikidata_music_entities_all.tsv` (`qid\tmbs\tdcs\tp18s\tenwikis\thuman`)
/// into MB-UUID and Discogs-artist-ID lookup maps.
pub fn load_wikidata_tsv(
    path: &Path,
    wd_by_mb: &mut HashMap<[u8; 16], WikidataInfo>,
    wd_by_dc: &mut HashMap<u32, WikidataInfo>,
) -> Result<u64, CompilerError> {
    let mut ignored = Vec::new();
    load_wikidata_tsv_with_pairs(path, wd_by_mb, wd_by_dc, &mut ignored)
}

/// Parse either 6-column `wikidata_music_entities_all.tsv` or 2-column
/// `mbid\tdc_id` TSV into lookup maps plus `atlas_credits::WikidataPair` rows.
pub fn load_wikidata_tsv_with_pairs(
    path: &Path,
    wd_by_mb: &mut HashMap<[u8; 16], WikidataInfo>,
    wd_by_dc: &mut HashMap<u32, WikidataInfo>,
    wd_pairs: &mut Vec<WikidataPair>,
) -> Result<u64, CompilerError> {
    let path_str = path.display().to_string();
    let file = File::open(path).map_err(|e| CompilerError::io(&path_str, e))?;
    let reader = BufReader::with_capacity(1 << 20, file);
    let mut rows = 0u64;

    for (line_idx, line_res) in reader.lines().enumerate() {
        let line = line_res.map_err(|e| CompilerError::io(&path_str, e))?;
        let trimmed_line = line.trim();
        if trimmed_line.is_empty() {
            continue;
        }
        let mut parts = line.split('\t');
        let col0 = parts.next().unwrap_or("").trim();
        let col1 = parts.next().unwrap_or("");
        let col2 = parts.next();

        if let Some(qid_digits) = col0.strip_prefix('Q')
            && is_canonical_decimal(qid_digits)
            && let Ok(qid) = qid_digits.parse::<u32>()
            && qid > 0
        {
            let mbs_s = col1;
            let dcs_s = col2.unwrap_or("");
            let imgs_s = parts.next().unwrap_or("");
            let enws_s = parts.next().unwrap_or("");

            let p18 = imgs_s
                .split('|')
                .map(str::trim)
                .find(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let enwiki = enws_s
                .split('|')
                .map(str::trim)
                .find(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let info = WikidataInfo { qid, p18, enwiki };

            let mut row_mbs: Vec<String> = Vec::new();
            for mb_s in mbs_s.split('|') {
                let lower = mb_s.trim().to_ascii_lowercase();
                if let Ok(uuid_b) = parse_uuid_bytes(&lower) {
                    wd_by_mb.entry(uuid_b).or_insert_with(|| info.clone());
                    row_mbs.push(lower);
                }
            }
            let mut row_dcs: Vec<String> = Vec::new();
            for dc_s in dcs_s.split('|') {
                let t = dc_s.trim();
                if is_canonical_decimal(t)
                    && let Ok(dc_id) = t.parse::<u32>()
                    && dc_id > 0
                {
                    wd_by_dc.entry(dc_id).or_insert_with(|| info.clone());
                    row_dcs.push(t.to_owned());
                }
            }
            for mb in &row_mbs {
                for dc in &row_dcs {
                    wd_pairs.push(WikidataPair(mb.clone(), dc.clone()));
                }
            }
            rows += 1;
            continue;
        }

        // 2-column `mbid\tdc_id` format (skip header row if any).
        let col0_low = col0.to_ascii_lowercase();
        if line_idx == 0 && parse_uuid_bytes(&col0_low).is_err() {
            continue;
        }
        if parse_uuid_bytes(&col0_low).is_ok() {
            let dc_t = col1.trim();
            if is_canonical_decimal(dc_t) && dc_t != "0" {
                wd_pairs.push(WikidataPair(col0_low, dc_t.to_owned()));
                rows += 1;
            }
        }
    }

    Ok(rows)
}

/// Load only `(mbid, dc_id)` Wikidata pairs from a 6-column or 2-column TSV.
pub fn load_wikidata_pairs(path: &Path) -> Result<Vec<WikidataPair>, CompilerError> {
    let mut by_mb = HashMap::new();
    let mut by_dc = HashMap::new();
    let mut pairs = Vec::new();
    load_wikidata_tsv_with_pairs(path, &mut by_mb, &mut by_dc, &mut pairs)?;
    Ok(pairs)
}

/// Load `crosswalk-artist` rows from a local TSV or CSV file (`discogs_artist_id`,
/// `mb_artist_gid` in either column order, with optional header).
pub fn load_crosswalk_artist_file(path: &Path) -> Result<Vec<CrosswalkArtistRow>, CompilerError> {
    let path_str = path.display().to_string();
    let file = File::open(path).map_err(|e| CompilerError::io(&path_str, e))?;
    let reader = BufReader::with_capacity(1 << 20, file);
    let mut out = Vec::new();

    for line_res in reader.lines() {
        let line = line_res.map_err(|e| CompilerError::io(&path_str, e))?;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let sep = if trimmed.contains('\t') { '\t' } else { ',' };
        let cols: Vec<&str> = trimmed
            .split(sep)
            .map(|c| c.trim().trim_matches('"'))
            .collect();
        if cols.len() < 2 {
            continue;
        }

        // Detect which column is the positive decimal Discogs ID and which is the MB UUID.
        let mut dc_id: Option<String> = None;
        let mut mb_gid: Option<String> = None;
        for c in &cols {
            let low = c.to_ascii_lowercase();
            if mb_gid.is_none() && parse_uuid_bytes(&low).is_ok() {
                mb_gid = Some(low);
            } else if dc_id.is_none()
                && is_canonical_decimal(c)
                && let Ok(n) = c.parse::<u32>()
                && n > 0
            {
                dc_id = Some((*c).to_owned());
            }
        }
        if let (Some(discogs_artist_id), Some(mb_artist_gid)) = (dc_id, mb_gid) {
            out.push(CrosswalkArtistRow {
                discogs_artist_id,
                mb_artist_gid,
            });
        }
    }

    Ok(out)
}

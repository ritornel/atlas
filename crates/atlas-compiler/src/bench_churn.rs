//! How much a new Discogs dump changes: `atlas-compiler bench-churn`.
//!
//! Reads the `releases.xml.gz` of two months, puts together the albums of the atlas that have
//! Discogs credits (`m:`, `dm:` and `dr:`), and compares:
//! - their `dc_p`, the shards of `albums` that change with it, and what a hub with 1,000
//!   albums would fetch;
//! - whose page (`people.dc`) an album is on, and the shards of `people` that change, with
//!   and without mastering (`M`) and artwork (`a`).
//!
//! Which MusicBrainz album has its credits from which entry is taken from the link log of a
//! build, for both months, so that only Discogs changes. Albums and pages then follow the
//! compiler's rules. It is still a model: it leaves out what an album has from a set or a
//! volume, and it counts before special-purpose artists are left out and long lists are cut.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use atlas_credits::display_dedup::is_mbid;
use atlas_credits::people_dc::derive_people_dc;
use atlas_credits::roles::RoleClass;
use atlas_credits::{
    ArtistIdLinks, BuildOptions, CrosswalkArtistRow, DiscogsCreditRow, DiscogsPart,
    DiscogsReleaseRow, DiscogsSelector, DiscogsTrackRow, SourceTables, WikidataPair,
    build_discogs_part_with_links,
};
use atlas_format::registry::{NamespaceId, shard_id};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::discogs_xml::{ParsedDiscogsRelease, stream_discogs_releases_xml};
use crate::error::CompilerError;
use crate::frag_io::{
    FragWriter, finish_frag_writers, frag_writer, get_str, get_u8, get_u32, put_str, put_u8,
    put_u32,
};
use crate::helpers::{is_eligible_standalone_release, read_exact_or_clean_eof, write_atomic};
use crate::link_log::LinkedAlbums;
use crate::lookups::{load_crosswalk_artist_file, load_wikidata_pairs};
use crate::pg::PgClient;

/// Configuration for `atlas-compiler bench-churn`.
#[derive(Debug, Clone)]
pub struct BenchChurnConfig {
    pub old_xml: PathBuf,
    pub new_xml: PathBuf,
    pub crosswalk: Option<PathBuf>,
    pub wikidata: Option<PathBuf>,
    pub link_log: PathBuf,
    pub out: PathBuf,
    pub work_dir: PathBuf,
    pub psql_cmd: String,
    pub use_pg: bool,
    pub n_buckets: usize,
    pub zstd_level: i32,
}

/// Churn counts for one kind of album.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlbumChurnStats {
    pub old_with_dc_p: u64,
    pub new_with_dc_p: u64,
    pub unchanged: u64,
    pub modified: u64,
    pub added: u64,
    pub removed: u64,
    pub total_union: u64,
    pub changed_total: u64,
    pub changed_pct_of_union: f64,
    pub changed_pct_of_old: f64,
}

impl AlbumChurnStats {
    fn finalize(&mut self) {
        self.total_union = self.unchanged + self.modified + self.added + self.removed;
        self.changed_total = self.modified + self.added + self.removed;
        self.changed_pct_of_union = pct(self.changed_total, self.total_union);
        self.changed_pct_of_old = pct(self.modified + self.removed, self.old_with_dc_p);
    }

    fn merge(&mut self, other: &Self) {
        self.old_with_dc_p += other.old_with_dc_p;
        self.new_with_dc_p += other.new_with_dc_p;
        self.unchanged += other.unchanged;
        self.modified += other.modified;
        self.added += other.added;
        self.removed += other.removed;
    }
}

/// Churn counts for `people.dc` records and 131,072-shard change rate.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeopleDcChurnStats {
    pub old_distinct_people: u64,
    pub new_distinct_people: u64,
    pub union_distinct_people: u64,
    pub changed_people_records: u64,
    pub people_record_change_pct: f64,
    pub old_total_entries: u64,
    pub new_total_entries: u64,
    pub n_shards: u32,
    pub changed_shards: u32,
    pub shard_change_rate: f64,
    pub projected_1000_person_hub_changed_shards: f64,
}

/// Full JSON report written by `atlas-compiler bench-churn`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchChurnReport {
    pub old_xml: String,
    pub new_xml: String,
    pub old_releases_streamed: u64,
    pub new_releases_streamed: u64,
    pub crosswalk_artist_rows: usize,
    pub wikidata_pairs: usize,
    pub linked_albums: usize,
    pub album_n_shards: u32,
    /// Albums that MusicBrainz has (`m:`).
    pub musicbrainz_albums: AlbumChurnStats,
    /// Masters (`dm:`) and releases without one (`dr:`) that only Discogs has.
    pub masters: AlbumChurnStats,
    pub standalones: AlbumChurnStats,
    pub combined_albums: AlbumChurnStats,
    pub album_non_empty_shards_union: u32,
    pub album_changed_shards: u32,
    pub album_shard_change_rate: f64,
    pub sampled_non_empty_shards: u32,
    pub mean_dc_p_shard_raw_bytes: f64,
    pub mean_dc_p_shard_wire_bytes: f64,
    pub expected_touched_shards_1000_albums: f64,
    pub projected_1000_album_hub_changed_shards: f64,
    pub projected_1000_album_hub_dc_p_monthly_egress_bytes: f64,
    pub people_dc_studio_only: PeopleDcChurnStats,
    pub people_dc_with_mastering_and_artwork: PeopleDcChurnStats,
    pub people_dc_extra_changed_records_from_m_a: i64,
    pub people_dc_extra_changed_shards_from_m_a: i64,
    pub elapsed_secs: f64,
}

/// Execute the 2-month Discogs churn benchmark and atomically write `cfg.out`.
pub fn run_bench_churn(cfg: &BenchChurnConfig) -> Result<BenchChurnReport, CompilerError> {
    let t0 = Instant::now();
    if !cfg.n_buckets.is_power_of_two() || cfg.n_buckets == 0 || cfg.n_buckets > 256 {
        return Err(CompilerError::InvalidArgs(format!(
            "--n-buckets must be a power of two in 1..=256, got {}",
            cfg.n_buckets
        )));
    }

    let album_n_shards = NamespaceId::Albums.spec().default_n_shards;
    let people_n_shards = NamespaceId::People.spec().default_n_shards;
    let shards_per_bucket = album_n_shards / (cfg.n_buckets as u32);

    // 1. Load ArtistIdLinks (zero PG when `--crosswalk` TSV/CSV provided or `--use-pg` false).
    let xwalk_rows: Vec<CrosswalkArtistRow> = if let Some(ref p) = cfg.crosswalk {
        load_crosswalk_artist_file(p)?
    } else if cfg.use_pg {
        let pg = PgClient::new(&cfg.psql_cmd);
        let mut rows = Vec::new();
        pg.stream_copy(
            "bench_churn.crosswalk_artist",
            "SELECT discogs_artist_id, mb_artist_gid::text FROM crosswalk.artist_mb_discogs",
            |row| {
                let dcid = row.req_u32(0, "xwalk_artist")?;
                let mbid = row.req_str(1, "xwalk_artist")?.to_ascii_lowercase();
                if dcid > 0 {
                    rows.push(CrosswalkArtistRow {
                        discogs_artist_id: dcid.to_string(),
                        mb_artist_gid: mbid,
                    });
                }
                Ok(())
            },
        )?;
        rows
    } else {
        Vec::new()
    };

    let wd_pairs: Vec<WikidataPair> = if let Some(ref p) = cfg.wikidata {
        load_wikidata_pairs(p)?
    } else {
        Vec::new()
    };

    let id_links = Arc::new(
        ArtistIdLinks::from_rows(&xwalk_rows, &wd_pairs)
            .map_err(|e| CompilerError::InvalidArgs(format!("artist_id_links: {e}")))?,
    );

    let linked = LinkedAlbums::load(&cfg.link_log)?;

    // 2. Partition old and new Discogs XML dumps into `n_buckets` disk files.
    let bucket_dir = cfg.work_dir.join("churn_buckets");
    if bucket_dir.exists() {
        fs::remove_dir_all(&bucket_dir)
            .map_err(|e| CompilerError::io(bucket_dir.display().to_string(), e))?;
    }
    fs::create_dir_all(&bucket_dir)
        .map_err(|e| CompilerError::io(bucket_dir.display().to_string(), e))?;

    let mut writers = Vec::with_capacity(cfg.n_buckets);
    for b in 0..cfg.n_buckets {
        let p = bucket_dir.join(format!("b{b:03}.bin"));
        let f = File::create(&p).map_err(|e| CompilerError::io(p.display().to_string(), e))?;
        writers.push(frag_writer(f, &p)?);
    }
    let mut buckets = Buckets {
        linked: &linked,
        n_shards: album_n_shards,
        shards_per_bucket,
        dir: &bucket_dir,
        writers,
        buf: Vec::with_capacity(4096),
    };
    let old_releases_streamed =
        stream_discogs_releases_xml(&cfg.old_xml, |rel| buckets.add(&rel, OLD))?;
    let new_releases_streamed =
        stream_discogs_releases_xml(&cfg.new_xml, |rel| buckets.add(&rel, NEW))?;
    finish_frag_writers(&bucket_dir, buckets.writers)?;

    // 3. Process each bucket sequentially (parallel across shards inside each bucket).
    let mut musicbrainz_albums = AlbumChurnStats::default();
    let mut masters = AlbumChurnStats::default();
    let mut standalones = AlbumChurnStats::default();
    let mut album_non_empty_shards_union = 0u32;
    let mut album_changed_shards = 0u32;
    let mut sampled_non_empty_shards = 0u32;
    let mut sampled_raw_bytes_total = 0u64;
    let mut sampled_wire_bytes_total = 0u64;

    let mut studio_tracker = PeopleChurnTracker::new(people_n_shards);
    let mut ma_tracker = PeopleChurnTracker::new(people_n_shards);

    for b in 0..cfg.n_buckets {
        let bpath = bucket_dir.join(format!("b{b:03}.bin"));
        let base_sid = (b as u32) * shards_per_bucket;
        let shards = load_churn_bucket(&bpath, base_sid, shards_per_bucket)?;
        let _ = fs::remove_file(&bpath);

        let shard_results: Vec<Result<ShardChurnOut, CompilerError>> = shards
            .into_par_iter()
            .enumerate()
            .map(|(local_idx, albums_map)| {
                let sid = base_sid + local_idx as u32;
                let sample_wire = sid.is_multiple_of(16);
                eval_churn_shard(
                    albums_map,
                    Arc::clone(&id_links),
                    &linked,
                    people_n_shards,
                    sample_wire,
                    cfg.zstd_level,
                )
            })
            .collect();

        for res in shard_results {
            let out = res?;
            musicbrainz_albums.merge(&out.musicbrainz_albums);
            masters.merge(&out.masters);
            standalones.merge(&out.standalones);
            if out.shard_non_empty {
                album_non_empty_shards_union += 1;
            }
            if out.shard_changed {
                album_changed_shards += 1;
            }
            if let Some((raw_len, wire_len)) = out.sampled_new_dc_p_bytes {
                sampled_non_empty_shards += 1;
                sampled_raw_bytes_total += raw_len as u64;
                sampled_wire_bytes_total += wire_len as u64;
            }
            studio_tracker.merge_shard(out.studio_people);
            ma_tracker.merge_shard(out.ma_people);
        }
    }
    let _ = fs::remove_dir_all(&bucket_dir);

    musicbrainz_albums.finalize();
    masters.finalize();
    standalones.finalize();
    let mut combined_albums = musicbrainz_albums.clone();
    combined_albums.merge(&masters);
    combined_albums.merge(&standalones);
    combined_albums.finalize();

    let album_shard_change_rate = album_changed_shards as f64 / f64::from(album_n_shards);
    let mean_dc_p_shard_raw_bytes = if sampled_non_empty_shards > 0 {
        sampled_raw_bytes_total as f64 / f64::from(sampled_non_empty_shards)
    } else {
        0.0
    };
    let mean_dc_p_shard_wire_bytes = if sampled_non_empty_shards > 0 {
        sampled_wire_bytes_total as f64 / f64::from(sampled_non_empty_shards)
    } else {
        0.0
    };

    let n_f = f64::from(album_n_shards);
    let expected_touched_shards_1000_albums = n_f * (1.0 - (1.0 - 1.0 / n_f).powi(1000));
    let projected_1000_album_hub_changed_shards =
        expected_touched_shards_1000_albums * album_shard_change_rate;
    let projected_1000_album_hub_dc_p_monthly_egress_bytes =
        projected_1000_album_hub_changed_shards * mean_dc_p_shard_wire_bytes;

    let people_dc_studio_only = studio_tracker.finalize();
    let people_dc_with_mastering_and_artwork = ma_tracker.finalize();
    let people_dc_extra_changed_records_from_m_a = people_dc_with_mastering_and_artwork
        .changed_people_records as i64
        - people_dc_studio_only.changed_people_records as i64;
    let people_dc_extra_changed_shards_from_m_a =
        i64::from(people_dc_with_mastering_and_artwork.changed_shards)
            - i64::from(people_dc_studio_only.changed_shards);

    let report = BenchChurnReport {
        old_xml: path_basename(&cfg.old_xml),
        new_xml: path_basename(&cfg.new_xml),
        old_releases_streamed,
        new_releases_streamed,
        crosswalk_artist_rows: xwalk_rows.len(),
        wikidata_pairs: wd_pairs.len(),
        linked_albums: linked.len(),
        album_n_shards,
        musicbrainz_albums,
        masters,
        standalones,
        combined_albums,
        album_non_empty_shards_union,
        album_changed_shards,
        album_shard_change_rate,
        sampled_non_empty_shards,
        mean_dc_p_shard_raw_bytes,
        mean_dc_p_shard_wire_bytes,
        expected_touched_shards_1000_albums,
        projected_1000_album_hub_changed_shards,
        projected_1000_album_hub_dc_p_monthly_egress_bytes,
        people_dc_studio_only,
        people_dc_with_mastering_and_artwork,
        people_dc_extra_changed_records_from_m_a,
        people_dc_extra_changed_shards_from_m_a,
        elapsed_secs: t0.elapsed().as_secs_f64(),
    };

    let json_bytes =
        serde_json::to_vec_pretty(&report).map_err(|e| CompilerError::Json(e.to_string()))?;
    write_atomic(&cfg.out, &json_bytes)?;

    Ok(report)
}

#[derive(Default)]
struct AlbumMonthInputs {
    releases: Vec<DiscogsReleaseRow>,
    tracks: Vec<DiscogsTrackRow>,
    credits: Vec<DiscogsCreditRow>,
}

#[derive(Default)]
struct ChurnAlbumAcc {
    old: AlbumMonthInputs,
    new: AlbumMonthInputs,
}

struct ShardPeopleDelta {
    old_people: Vec<[u8; 16]>,
    new_people: Vec<[u8; 16]>,
    changed_people: Vec<[u8; 16]>,
    changed_shards: Vec<u32>,
    old_entries: u64,
    new_entries: u64,
}

struct ShardChurnOut {
    musicbrainz_albums: AlbumChurnStats,
    masters: AlbumChurnStats,
    standalones: AlbumChurnStats,
    shard_non_empty: bool,
    shard_changed: bool,
    sampled_new_dc_p_bytes: Option<(usize, usize)>,
    studio_people: ShardPeopleDelta,
    ma_people: ShardPeopleDelta,
}

struct PeopleChurnTracker {
    n_shards: u32,
    old_people: HashSet<[u8; 16]>,
    new_people: HashSet<[u8; 16]>,
    changed_people: HashSet<[u8; 16]>,
    changed_shard_bits: Vec<u64>,
    old_entries: u64,
    new_entries: u64,
}

impl PeopleChurnTracker {
    fn new(n_shards: u32) -> Self {
        let words = (n_shards as usize).div_ceil(64);
        Self {
            n_shards,
            old_people: HashSet::new(),
            new_people: HashSet::new(),
            changed_people: HashSet::new(),
            changed_shard_bits: vec![0u64; words],
            old_entries: 0,
            new_entries: 0,
        }
    }

    fn merge_shard(&mut self, delta: ShardPeopleDelta) {
        self.old_people.extend(delta.old_people);
        self.new_people.extend(delta.new_people);
        self.changed_people.extend(delta.changed_people);
        for sid in delta.changed_shards {
            let idx = (sid as usize) / 64;
            let bit = (sid as usize) % 64;
            if let Some(word) = self.changed_shard_bits.get_mut(idx) {
                *word |= 1u64 << bit;
            }
        }
        self.old_entries += delta.old_entries;
        self.new_entries += delta.new_entries;
    }

    fn finalize(self) -> PeopleDcChurnStats {
        let old_n = self.old_people.len() as u64;
        let new_n = self.new_people.len() as u64;
        let mut union = self.old_people;
        union.extend(self.new_people);
        let union_n = union.len() as u64;
        let changed_records = self.changed_people.len() as u64;
        let changed_shards: u32 = self.changed_shard_bits.iter().map(|w| w.count_ones()).sum();
        let shard_change_rate = changed_shards as f64 / f64::from(self.n_shards);
        let n_f = f64::from(self.n_shards);
        let touched = n_f * (1.0 - (1.0 - 1.0 / n_f).powi(1000));
        PeopleDcChurnStats {
            old_distinct_people: old_n,
            new_distinct_people: new_n,
            union_distinct_people: union_n,
            changed_people_records: changed_records,
            people_record_change_pct: pct(changed_records, union_n),
            old_total_entries: self.old_entries,
            new_total_entries: self.new_entries,
            n_shards: self.n_shards,
            changed_shards,
            shard_change_rate,
            projected_1000_person_hub_changed_shards: touched * shard_change_rate,
        }
    }
}

fn eval_churn_shard(
    albums_map: HashMap<String, ChurnAlbumAcc>,
    id_links: Arc<ArtistIdLinks>,
    linked: &LinkedAlbums,
    people_n_shards: u32,
    sample_wire: bool,
    zstd_level: i32,
) -> Result<ShardChurnOut, CompilerError> {
    let mut musicbrainz_albums = AlbumChurnStats::default();
    let mut masters = AlbumChurnStats::default();
    let mut standalones = AlbumChurnStats::default();
    let mut shard_non_empty = false;
    let mut shard_changed = false;
    let mut new_dc_p_concat = Vec::new();

    let mut studio_people = ShardPeopleDelta {
        old_people: Vec::new(),
        new_people: Vec::new(),
        changed_people: Vec::new(),
        changed_shards: Vec::new(),
        old_entries: 0,
        new_entries: 0,
    };
    let mut ma_people = ShardPeopleDelta {
        old_people: Vec::new(),
        new_people: Vec::new(),
        changed_people: Vec::new(),
        changed_shards: Vec::new(),
        old_entries: 0,
        new_entries: 0,
    };

    let mut sorted_albums: Vec<(String, ChurnAlbumAcc)> = albums_map.into_iter().collect();
    sorted_albums.sort_by(|a, b| a.0.cmp(&b.0));

    for (album_key, acc) in sorted_albums {
        let in_musicbrainz = album_key.starts_with("m:");
        let master = match album_key.strip_prefix("dm:") {
            Some(mid) => Some(mid.to_owned()),
            None => linked.master_of(&album_key).map(|mid| mid.to_string()),
        };
        let old_part = build_month_dc_part(acc.old, Arc::clone(&id_links), master.as_deref())?;
        let new_part = build_month_dc_part(acc.new, Arc::clone(&id_links), master.as_deref())?;

        if old_part.is_none() && new_part.is_none() {
            continue;
        }
        shard_non_empty = true;

        let old_bytes = old_part
            .as_ref()
            .map(|p| p.to_compact_json())
            .transpose()
            .map_err(|e| CompilerError::Json(e.to_string()))?;
        let new_bytes = new_part
            .as_ref()
            .map(|p| p.to_compact_json())
            .transpose()
            .map_err(|e| CompilerError::Json(e.to_string()))?;

        let stats = if in_musicbrainz {
            &mut musicbrainz_albums
        } else if master.is_some() {
            &mut masters
        } else {
            &mut standalones
        };
        if old_bytes.is_some() {
            stats.old_with_dc_p += 1;
        }
        if let Some(ref nb) = new_bytes {
            stats.new_with_dc_p += 1;
            if sample_wire {
                new_dc_p_concat.extend_from_slice(nb);
            }
        }
        match (&old_bytes, &new_bytes) {
            (Some(ob), Some(nb)) if ob == nb => {
                stats.unchanged += 1;
            }
            (Some(_), Some(_)) => {
                stats.modified += 1;
                shard_changed = true;
            }
            (None, Some(_)) => {
                stats.added += 1;
                shard_changed = true;
            }
            (Some(_), None) => {
                stats.removed += 1;
                shard_changed = true;
            }
            (None, None) => {}
        }

        for (with_m_a, people) in [(false, &mut studio_people), (true, &mut ma_people)] {
            record_people_delta(
                old_part.as_ref(),
                new_part.as_ref(),
                with_m_a,
                in_musicbrainz,
                people_n_shards,
                people,
            )?;
        }
    }

    let sampled_new_dc_p_bytes = if sample_wire && !new_dc_p_concat.is_empty() {
        let comp = zstd::stream::encode_all(new_dc_p_concat.as_slice(), zstd_level)
            .map_err(|e| CompilerError::io("bench_churn_zstd", e))?;
        Some((new_dc_p_concat.len(), comp.len()))
    } else {
        None
    };

    Ok(ShardChurnOut {
        musicbrainz_albums,
        masters,
        standalones,
        shard_non_empty,
        shard_changed,
        sampled_new_dc_p_bytes,
        studio_people,
        ma_people,
    })
}

/// The part of an album with a master is built from that master's releases, and any other from
/// all the releases it has.
fn build_month_dc_part(
    inputs: AlbumMonthInputs,
    id_links: Arc<ArtistIdLinks>,
    master: Option<&str>,
) -> Result<Option<DiscogsPart>, CompilerError> {
    if inputs.releases.is_empty() || inputs.credits.is_empty() {
        return Ok(None);
    }
    let selector = match master {
        Some(mid) => DiscogsSelector::Master(mid.to_owned()),
        None => DiscogsSelector::Releases(inputs.releases.iter().map(|r| r.id.clone()).collect()),
    };
    let tables = SourceTables {
        discogs_release: inputs.releases,
        discogs_track: inputs.tracks,
        discogs_credit: inputs.credits,
        ..SourceTables::default()
    };
    build_discogs_part_with_links(&tables, id_links, &selector, &BuildOptions::detail_only())
        .map_err(|e| CompilerError::InvalidArgs(format!("churn dc_part({selector:?}): {e}")))
}

fn record_people_delta(
    old_part: Option<&DiscogsPart>,
    new_part: Option<&DiscogsPart>,
    include_m_a: bool,
    one_is_enough: bool,
    people_n_shards: u32,
    out: &mut ShardPeopleDelta,
) -> Result<(), CompilerError> {
    let old_map = group_people_classes(old_part, include_m_a, one_is_enough);
    let new_map = group_people_classes(new_part, include_m_a, one_is_enough);

    for (pkey, classes) in &old_map {
        out.old_entries += classes.len() as u64;
        out.old_people.push(hash128(pkey.as_bytes()));
    }
    for (pkey, classes) in &new_map {
        out.new_entries += classes.len() as u64;
        out.new_people.push(hash128(pkey.as_bytes()));
    }

    let mut all_keys: BTreeSet<&str> = BTreeSet::new();
    for k in old_map.keys() {
        all_keys.insert(k.as_str());
    }
    for k in new_map.keys() {
        all_keys.insert(k.as_str());
    }

    for pkey in all_keys {
        if old_map.get(pkey) != new_map.get(pkey) {
            out.changed_people.push(hash128(pkey.as_bytes()));
            let psid = shard_id(pkey.as_bytes(), people_n_shards)?;
            out.changed_shards.push(psid);
        }
    }
    Ok(())
}

fn group_people_classes(
    part: Option<&DiscogsPart>,
    include_m_a: bool,
    one_is_enough: bool,
) -> BTreeMap<String, BTreeSet<RoleClass>> {
    let mut map: BTreeMap<String, BTreeSet<RoleClass>> = BTreeMap::new();
    let Some(dc) = part else {
        return map;
    };
    for (person_key, class) in derive_people_dc(dc, include_m_a, one_is_enough) {
        let pkey = if is_mbid(&person_key) {
            format!("a:{person_key}")
        } else if let Ok(dc_id) = person_key.parse::<u32>()
            && dc_id > 0
        {
            format!("da:{dc_id}")
        } else {
            continue;
        };
        map.entry(pkey).or_default().insert(class);
    }
    map
}

fn hash128(bytes: &[u8]) -> [u8; 16] {
    let h = blake3::hash(bytes);
    let mut out = [0u8; 16];
    out.copy_from_slice(&h.as_bytes()[..16]);
    out
}

/// The month of a row.
const OLD: u8 = 0;
const NEW: u8 = 1;

/// Files on disk with the releases of both months, by the shard of their albums.
struct Buckets<'a> {
    linked: &'a LinkedAlbums,
    n_shards: u32,
    shards_per_bucket: u32,
    dir: &'a Path,
    writers: Vec<FragWriter>,
    buf: Vec<u8>,
}

impl Buckets<'_> {
    /// Writes a release to every album that has it, as the compiler does: to those it is an
    /// edition of, and to its master's, or if nothing links it to one of its own.
    fn add(&mut self, rel: &ParsedDiscogsRelease, month: u8) -> Result<(), CompilerError> {
        let mut albums = self.linked.of_release(rel.release_id).to_vec();
        if let Some(mid) = rel.master_id {
            match self.linked.of_master(mid) {
                [] => albums.push(format!("dm:{mid}")),
                linked => albums.extend_from_slice(linked),
            }
        } else if albums.is_empty()
            && !self.linked.only_opens(rel.release_id)
            && is_eligible_standalone_release(rel.track_count(), rel.has_classed_credit())
        {
            albums.push(format!("dr:{}", rel.release_id));
        }
        // An album can have a release both ways, if it left or joined the master since.
        albums.sort_unstable();
        albums.dedup();
        let artist_ids_pipe = rel
            .artist_ids
            .iter()
            .copied()
            .filter(|&id| id > 0)
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join("|");

        let buf = &mut self.buf;
        buf.clear();
        put_u32(buf, rel.release_id);
        put_u32(buf, rel.master_id.unwrap_or(0));
        put_str(buf, &artist_ids_pipe);

        // Lossless: zero-credit editions do not need tracks to build `DiscogsPart`.
        if rel.credits.is_empty() {
            put_u32(buf, 0);
            put_u32(buf, 0);
        } else {
            put_u32(buf, rel.tracks.len() as u32);
            for t in &rel.tracks {
                put_u32(buf, t.seq);
                put_str(buf, &t.position);
                put_str(buf, &t.title);
            }
            put_u32(buf, rel.credits.len() as u32);
            for c in &rel.credits {
                put_str(buf, &c.track_pos);
                put_u32(buf, c.artist_id.unwrap_or(0));
                put_str(buf, &c.artist_name);
                put_str(buf, &c.role);
                put_str(buf, &c.credited_as);
            }
        }

        for album_key in &albums {
            let sid = shard_id(album_key.as_bytes(), self.n_shards)?;
            let b = (sid / self.shards_per_bucket) as usize;
            let mut head = Vec::with_capacity(64);
            put_u32(&mut head, sid);
            put_u8(&mut head, month);
            put_str(&mut head, album_key);
            let len = u32::try_from(head.len() + buf.len()).map_err(|_| {
                CompilerError::InvalidArgs("churn release record exceeds u32".into())
            })?;
            [&len.to_le_bytes()[..], &head, buf]
                .into_iter()
                .try_for_each(|bytes| self.writers[b].write_all(bytes))
                .map_err(|e| {
                    let path = self.dir.join(format!("b{b:03}.bin"));
                    CompilerError::io(path.display().to_string(), e)
                })?;
        }
        Ok(())
    }
}

fn load_churn_bucket(
    path: &Path,
    base_sid: u32,
    shards_per_bucket: u32,
) -> Result<Vec<HashMap<String, ChurnAlbumAcc>>, CompilerError> {
    let path_str = path.display().to_string();
    let file = File::open(path).map_err(|e| CompilerError::io(&path_str, e))?;
    let frames = zstd::Decoder::new(file).map_err(|e| CompilerError::io(&path_str, e))?;
    let mut reader = BufReader::with_capacity(1 << 20, frames);
    let mut shards: Vec<HashMap<String, ChurnAlbumAcc>> =
        (0..shards_per_bucket).map(|_| HashMap::new()).collect();
    let mut len_buf = [0u8; 4];
    let mut payload = Vec::with_capacity(4096);

    loop {
        if !read_exact_or_clean_eof(&mut reader, &mut len_buf)
            .map_err(|e| CompilerError::io(&path_str, e))?
        {
            break;
        }
        let plen = u32::from_le_bytes(len_buf) as usize;
        payload.resize(plen, 0);
        reader
            .read_exact(&mut payload)
            .map_err(|e| CompilerError::io(&path_str, e))?;

        let mut cur = payload.as_slice();
        let (
            Some(sid),
            Some(month_flag),
            Some(album_key),
            Some(rid),
            Some(mid),
            Some(aids),
            Some(nt),
        ) = (
            get_u32(&mut cur),
            get_u8(&mut cur),
            get_str(&mut cur),
            get_u32(&mut cur),
            get_u32(&mut cur),
            get_str(&mut cur),
            get_u32(&mut cur),
        )
        else {
            continue;
        };

        let local = sid.saturating_sub(base_sid) as usize;
        if local >= shards.len() {
            continue;
        }
        let acc = shards[local].entry(album_key.to_owned()).or_default();
        let target = if month_flag == OLD {
            &mut acc.old
        } else {
            &mut acc.new
        };

        let rid_s = rid.to_string();
        target.releases.push(DiscogsReleaseRow {
            id: rid_s.clone(),
            master_id: if mid > 0 {
                mid.to_string()
            } else {
                String::new()
            },
            artist_ids: aids.to_owned(),
        });
        for _ in 0..nt {
            let (Some(seq), Some(pos), Some(title)) =
                (get_u32(&mut cur), get_str(&mut cur), get_str(&mut cur))
            else {
                break;
            };
            target.tracks.push(DiscogsTrackRow {
                release_id: rid_s.clone(),
                seq: seq.to_string(),
                position: pos.to_owned(),
                title: title.to_owned(),
            });
        }
        let Some(nc) = get_u32(&mut cur) else {
            continue;
        };
        for _ in 0..nc {
            let (Some(tpos), Some(aid), Some(aname), Some(role), Some(anv)) = (
                get_str(&mut cur),
                get_u32(&mut cur),
                get_str(&mut cur),
                get_str(&mut cur),
                get_str(&mut cur),
            ) else {
                break;
            };
            target.credits.push(DiscogsCreditRow {
                release_id: rid_s.clone(),
                track_pos: tpos.to_owned(),
                artist_id: if aid > 0 {
                    aid.to_string()
                } else {
                    String::new()
                },
                artist_name: aname.to_owned(),
                role: role.to_owned(),
                credited_as: anv.to_owned(),
            });
        }
    }

    Ok(shards)
}

fn path_basename(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn pct(num: u64, den: u64) -> f64 {
    if den == 0 {
        0.0
    } else {
        (num as f64) * 100.0 / (den as f64)
    }
}

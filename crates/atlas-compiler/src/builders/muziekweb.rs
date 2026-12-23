use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::BufRead;
use std::path::Path;

use atlas_format::caps::CorpusCensus;
use atlas_format::codec::ObjectClass;
use atlas_format::dur_ds::{format_uuid_bytes, parse_uuid_bytes};
use atlas_format::manifest::{BlobMeta, NamespaceMeta};
use atlas_format::normalize::normalize_barcode;
use atlas_format::records::{MuziekwebPerformer, MuziekwebRecord};
use atlas_format::registry::NamespaceId;
use serde_json::{Value, json};

use crate::census::{NamespaceStats, observe_muziekweb_census};
use crate::error::CompilerError;
use crate::helpers::{drain_to_eof, open_gz_file};
use crate::lookups::SharedLookups;
use crate::shard_writer::{BlobStore, NamespacePartitioner};

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const OWL_SAMEAS: &str = "http://www.w3.org/2002/07/owl#sameAs";
const SKOS_PREF: &str = "http://www.w3.org/2004/02/skos/core#prefLabel";
const SKOS_ALT: &str = "http://www.w3.org/2004/02/skos/core#altLabel";
const RDFS_LABEL: &str = "http://www.w3.org/2000/01/rdf-schema#label";
const SKOS_BROADER: &str = "http://www.w3.org/2004/02/skos/core#broader";
const MW_GENRE: &str = "https://data.muziekweb.nl/vocab/genre";
const MW_EAN: &str = "https://data.muziekweb.nl/vocab/ean";
const MW_ORDER_INFO: &str = "https://data.muziekweb.nl/vocab/orderInformation";
const MW_ALBUM: &str = "https://data.muziekweb.nl/vocab/album";
const MW_PERFORMER: &str = "https://data.muziekweb.nl/vocab/performer";

const TYPE_ALBUM: &str = "https://data.muziekweb.nl/vocab/Album";
const TYPE_GENRE: &str = "https://data.muziekweb.nl/vocab/Genre";

#[derive(Debug, Default)]
struct RawTaxNode {
    lang_labels: BTreeMap<String, String>,
    broader: BTreeSet<String>,
}

/// Output of compiling `layer2/muziekweb` (`0x0010`), including the
/// content-addressed `vocab_mw_genres` manifest blob.
#[derive(Debug)]
pub struct MuziekwebOutput {
    pub meta: NamespaceMeta,
    pub stats: NamespaceStats,
    pub census: CorpusCensus,
    pub vocab_blob: Option<BlobMeta>,
}

/// Compile `layer2/muziekweb` (`0x0010`, 512 shards) from `flat_full.nt.gz`
/// (EOF-drained gzip), producing `vocab_mw_genres` and linked album records.
#[allow(clippy::too_many_arguments)]
pub fn build_muziekweb(
    nt_gz_path: &Path,
    lookups: &SharedLookups,
    out_dir: &Path,
    work_dir: &Path,
    gen_id: &str,
    zstd_level: i32,
    blob_store: &BlobStore,
) -> Result<MuziekwebOutput, CompilerError> {
    let mut reader = open_gz_file(nt_gz_path)?;
    let path_str = nt_gz_path.display().to_string();

    let mut typed_genre_ids: BTreeSet<String> = BTreeSet::new();
    let mut raw_tax_nodes: HashMap<String, RawTaxNode> = HashMap::new();
    let mut album_ids: HashSet<String> = HashSet::new();

    let mut album_mb_rgs: HashMap<String, Vec<[u8; 16]>> = HashMap::new();
    let mut album_mb_rels: HashMap<String, Vec<[u8; 16]>> = HashMap::new();
    let mut album_dc_masters: HashMap<String, Vec<u32>> = HashMap::new();
    let mut album_dc_rels: HashMap<String, Vec<u32>> = HashMap::new();
    let mut album_direct_eans: HashMap<String, Vec<String>> = HashMap::new();
    let mut album_orders: HashMap<String, Vec<String>> = HashMap::new();
    let mut order_eans: HashMap<String, Vec<String>> = HashMap::new();
    let mut album_genres: HashMap<String, Vec<String>> = HashMap::new();
    let mut raw_album_perf_edges: Vec<(String, String)> = Vec::new();
    let mut perf_pref_labels: HashMap<String, String> = HashMap::new();
    let mut perf_rdfs_labels: HashMap<String, String> = HashMap::new();

    let mut line = String::with_capacity(512);
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| CompilerError::io(&path_str, e))?;
        if n == 0 {
            break;
        }
        let s_line = line.trim();
        if s_line.is_empty()
            || s_line.starts_with('#')
            || s_line == "MESSAGE"
            || s_line.starts_with("VERSION ")
        {
            continue;
        }
        let Some((subj, pred, obj)) = parse_nt_triple(s_line) else {
            continue;
        };
        let sid = short_uri_id(subj);

        if pred == RDF_TYPE {
            if let Some(uri) = parse_nt_uri(obj) {
                if uri == TYPE_ALBUM {
                    album_ids.insert(sid.to_owned());
                } else if uri == TYPE_GENRE {
                    typed_genre_ids.insert(sid.to_owned());
                    raw_tax_nodes.entry(sid.to_owned()).or_default();
                }
            }
            continue;
        }

        if pred == OWL_SAMEAS {
            if let Some(uri) = parse_nt_uri(obj) {
                if let Some(uuid) = extract_mb_uuid(uri, "musicbrainz.org/release/") {
                    album_mb_rels.entry(sid.to_owned()).or_default().push(uuid);
                } else if let Some(uuid) = extract_mb_uuid(uri, "musicbrainz.org/release-group/") {
                    album_mb_rgs.entry(sid.to_owned()).or_default().push(uuid);
                } else if let Some(mid) = extract_trailing_u32(uri, "discogs.com/master/") {
                    album_dc_masters
                        .entry(sid.to_owned())
                        .or_default()
                        .push(mid);
                } else if let Some(rid) = extract_trailing_u32(uri, "discogs.com/release/") {
                    album_dc_rels.entry(sid.to_owned()).or_default().push(rid);
                }
            }
            continue;
        }

        if pred == MW_EAN {
            if let Some((val, _)) = parse_nt_literal(obj)
                && let Some(nb) = normalize_barcode(&val)
            {
                order_eans
                    .entry(sid.to_owned())
                    .or_default()
                    .push(nb.clone());
                if sid.starts_with('A') || sid.starts_with("HFD") {
                    album_direct_eans
                        .entry(sid.to_owned())
                        .or_default()
                        .push(nb);
                }
            }
            continue;
        }

        if pred == MW_ORDER_INFO {
            if let Some(uri) = parse_nt_uri(obj) {
                album_orders
                    .entry(sid.to_owned())
                    .or_default()
                    .push(short_uri_id(uri).to_owned());
            }
            continue;
        }

        if pred == MW_GENRE {
            if let Some(uri) = parse_nt_uri(obj) {
                album_genres
                    .entry(sid.to_owned())
                    .or_default()
                    .push(short_uri_id(uri).to_owned());
            }
            continue;
        }

        if pred == MW_ALBUM {
            if let Some(uri) = parse_nt_uri(obj) {
                raw_album_perf_edges.push((short_uri_id(uri).to_owned(), sid.to_owned()));
            }
            continue;
        }

        if pred == MW_PERFORMER {
            if let Some(uri) = parse_nt_uri(obj) {
                raw_album_perf_edges.push((sid.to_owned(), short_uri_id(uri).to_owned()));
            }
            continue;
        }

        if sid.starts_with('M') && (pred == SKOS_PREF || pred == RDFS_LABEL) {
            if let Some((val, _)) = parse_nt_literal(obj)
                && !val.is_empty()
            {
                if pred == SKOS_PREF {
                    perf_pref_labels.entry(sid.to_owned()).or_insert(val);
                } else {
                    perf_rdfs_labels.entry(sid.to_owned()).or_insert(val);
                }
            }
            continue;
        }

        if (sid.starts_with("CAT") || sid.starts_with("HFD") || sid.starts_with("T00"))
            && matches!(pred, SKOS_PREF | SKOS_ALT | RDFS_LABEL | SKOS_BROADER)
        {
            let node = raw_tax_nodes.entry(sid.to_owned()).or_default();
            if pred == SKOS_BROADER {
                if let Some(uri) = parse_nt_uri(obj) {
                    node.broader.insert(short_uri_id(uri).to_owned());
                }
            } else if let Some((val, Some(lang))) = parse_nt_literal(obj)
                && matches!(lang.as_str(), "nl" | "en" | "fr" | "de")
            {
                node.lang_labels.entry(lang).or_insert(val);
            }
        }
    }
    drain_to_eof(reader, nt_gz_path)?;

    // Build and write `vocab_mw_genres` blob for all typed active genres.
    let mut vocab_map: BTreeMap<String, Value> = BTreeMap::new();
    for gid in &typed_genre_ids {
        let Some(node) = raw_tax_nodes.get(gid) else {
            continue;
        };
        let mut obj = serde_json::Map::new();
        for lang in ["nl", "en", "fr", "de"] {
            if let Some(lbl) = node.lang_labels.get(lang) {
                obj.insert(lang.to_owned(), Value::String(lbl.clone()));
            }
        }
        if !node.broader.is_empty() {
            let broader: Vec<Value> = node
                .broader
                .iter()
                .filter(|b| typed_genre_ids.contains(*b))
                .map(|b| Value::String(b.clone()))
                .collect();
            if !broader.is_empty() {
                obj.insert("broader".to_owned(), Value::Array(broader));
            }
        }
        vocab_map.insert(gid.clone(), json!(obj));
    }
    let vocab_blob = if !vocab_map.is_empty() {
        let vocab_bytes =
            serde_json::to_vec(&vocab_map).map_err(|e| CompilerError::Json(e.to_string()))?;
        Some(blob_store.write_blob(&vocab_bytes, zstd_level, ObjectClass::MetaBlob)?)
    } else {
        None
    };

    // Deduplicate album -> performers.
    let mut album_performers: HashMap<String, BTreeSet<String>> = HashMap::new();
    for (aid, pid) in raw_album_perf_edges {
        if album_ids.contains(&aid) {
            album_performers.entry(aid).or_default().insert(pid);
        }
    }

    // Resolve each linked Muziekweb album onto canonical keys (`m:`, `dm:`, `bc:`).
    let mut by_key: HashMap<String, MuziekwebRecord> = HashMap::new();
    let mut sorted_albums: Vec<String> = album_ids.into_iter().collect();
    sorted_albums.sort();

    for mw_id in sorted_albums {
        let mut genres: Vec<String> = album_genres
            .remove(&mw_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|g| typed_genre_ids.contains(g))
            .collect();
        genres.sort();
        genres.dedup();

        let performers: Vec<MuziekwebPerformer> = album_performers
            .remove(&mw_id)
            .unwrap_or_default()
            .into_iter()
            .map(|pid| {
                let name = perf_pref_labels
                    .get(&pid)
                    .or_else(|| perf_rdfs_labels.get(&pid))
                    .cloned()
                    .unwrap_or_default();
                MuziekwebPerformer {
                    mw_id: pid,
                    n: name,
                }
            })
            .collect();

        if genres.is_empty() && performers.is_empty() {
            continue;
        }

        let mut target_keys: BTreeSet<String> = BTreeSet::new();

        if let Some(rgs) = album_mb_rgs.get(&mw_id) {
            for rg in rgs {
                target_keys.insert(format!("m:{}", format_uuid_bytes(rg)));
            }
        }
        if let Some(rels) = album_mb_rels.get(&mw_id) {
            for rel in rels {
                if let Some(rg) = lookups.mb_rel_gid_to_rg_gid.get(rel) {
                    target_keys.insert(format!("m:{}", format_uuid_bytes(rg)));
                }
            }
        }
        if let Some(mids) = album_dc_masters.get(&mw_id) {
            for &mid in mids {
                if let Some(rg) = lookups.dc_master_to_rg_gid.get(&mid) {
                    target_keys.insert(format!("m:{}", format_uuid_bytes(rg)));
                } else {
                    target_keys.insert(format!("dm:{mid}"));
                }
            }
        }
        if let Some(rids) = album_dc_rels.get(&mw_id) {
            for &rid in rids {
                if let Some(rg) = lookups.dc_rel_to_rg_gid(rid) {
                    target_keys.insert(format!("m:{}", format_uuid_bytes(&rg)));
                }
            }
        }

        // Collect normalized EANs via direct EANs + orderInformation.
        let mut eans: BTreeSet<String> = BTreeSet::new();
        if let Some(direct) = album_direct_eans.get(&mw_id) {
            for e in direct {
                eans.insert(e.clone());
            }
        }
        if let Some(oids) = album_orders.get(&mw_id) {
            for oid in oids {
                if let Some(oe) = order_eans.get(oid) {
                    for e in oe {
                        eans.insert(e.clone());
                    }
                }
            }
        }
        if target_keys.is_empty() {
            for ean in eans {
                target_keys.insert(format!("bc:{ean}"));
            }
        }

        if target_keys.is_empty() {
            continue;
        }

        let rec = MuziekwebRecord {
            mw_url: Some(format!("https://www.muziekweb.nl/Link/{mw_id}/")),
            mw_id,
            genres,
            performers,
        };

        for key in target_keys {
            let replace = match by_key.get(&key) {
                None => true,
                Some(prev) => {
                    let prev_score = prev.genres.len() + prev.performers.len();
                    let new_score = rec.genres.len() + rec.performers.len();
                    new_score > prev_score || (new_score == prev_score && rec.mw_id < prev.mw_id)
                }
            };
            if replace {
                by_key.insert(key, rec.clone());
            }
        }
    }

    let mut part = NamespacePartitioner::create(NamespaceId::Layer2Muziekweb, work_dir, None)?;
    let mut census = CorpusCensus::default();

    for (key, rec) in by_key {
        observe_muziekweb_census(&mut census, &rec);
        let body = serde_json::to_vec(&rec).map_err(|e| CompilerError::Json(e.to_string()))?;
        part.push(key.as_bytes(), &body)?;
    }

    let (meta, stats, census) = part.finalize(out_dir, gen_id, zstd_level, blob_store, census)?;
    Ok(MuziekwebOutput {
        meta,
        stats,
        census,
        vocab_blob,
    })
}

fn parse_nt_triple(line: &str) -> Option<(&str, &str, &str)> {
    let rest = line.strip_prefix('<')?;
    let subj_end = rest.find('>')?;
    let subj = &rest[..subj_end];
    let rest = rest[subj_end + 1..].trim_start();
    let rest = rest.strip_prefix('<')?;
    let pred_end = rest.find('>')?;
    let pred = &rest[..pred_end];
    let rest = rest[pred_end + 1..].trim_start();
    let obj = rest.strip_suffix('.')?.trim_end();
    Some((subj, pred, obj))
}

fn parse_nt_uri(obj: &str) -> Option<&str> {
    obj.strip_prefix('<')?.strip_suffix('>')
}

fn short_uri_id(uri: &str) -> &str {
    uri.rsplit('/').next().unwrap_or(uri)
}

fn parse_nt_literal(obj: &str) -> Option<(String, Option<String>)> {
    let rest = obj.strip_prefix('"')?;
    let mut escaped = false;
    let mut close_idx = None;
    for (idx, ch) in rest.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            close_idx = Some(idx);
            break;
        }
    }
    let end = close_idx?;
    let raw_val = &rest[..end];
    let tail = &rest[end + 1..];
    let lang = tail.strip_prefix('@').map(|l| l.to_ascii_lowercase());
    Some((unescape_nt_literal(raw_val), lang))
}

fn unescape_nt_literal(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('u') => {
                    let hex_s: String = chars.by_ref().take(4).collect();
                    if let Ok(cp) = u32::from_str_radix(&hex_s, 16)
                        && let Some(c) = char::from_u32(cp)
                    {
                        out.push(c);
                    }
                }
                Some('U') => {
                    let hex_s: String = chars.by_ref().take(8).collect();
                    if let Ok(cp) = u32::from_str_radix(&hex_s, 16)
                        && let Some(c) = char::from_u32(cp)
                    {
                        out.push(c);
                    }
                }
                Some(other) => out.push(other),
                None => break,
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn extract_mb_uuid(uri: &str, marker: &str) -> Option<[u8; 16]> {
    let lower = uri.to_ascii_lowercase();
    let idx = lower.find(marker)?;
    let start = idx + marker.len();
    let cand = lower.get(start..start + 36)?;
    parse_uuid_bytes(cand).ok()
}

fn extract_trailing_u32(uri: &str, marker: &str) -> Option<u32> {
    let lower = uri.to_ascii_lowercase();
    let idx = lower.find(marker)?;
    let tail = &lower[idx + marker.len()..];
    let digits: String = tail.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<u32>().ok().filter(|&v| v > 0)
}

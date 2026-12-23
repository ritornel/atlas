use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use atlas_format::caps::CorpusCensus;
use atlas_format::manifest::NamespaceMeta;
use atlas_format::normalize::{decode_discid, normalize_barcode};
use atlas_format::records::CdStubRecord;
use atlas_format::registry::NamespaceId;
use bzip2::read::BzDecoder;
use tar::Archive;

use crate::census::{NamespaceStats, observe_cdstub_census};
use crate::error::CompilerError;
use crate::pg::unescape_pg_copy_field;
use crate::shard_writer::{BlobStore, NamespacePartitioner};

struct RawStubRelease {
    artist: String,
    title: String,
    barcode: Option<String>,
    lookup_count: u32,
}

/// Compile `id/cdstubs` (`0x0005`, 4,096 shards) by streaming
/// `mbdump-cdstubs.tar.bz2` (`mbdump/release_raw` + `mbdump/cdtoc_raw`).
pub fn build_cdstubs(
    id_inputs_dir: &Path,
    out_dir: &Path,
    work_dir: &Path,
    gen_id: &str,
    zstd_level: i32,
    blob_store: &BlobStore,
) -> Result<(NamespaceMeta, NamespaceStats, CorpusCensus), CompilerError> {
    let tar_path = id_inputs_dir.join("mbdump-cdstubs.tar.bz2");
    let path_str = tar_path.display().to_string();
    let file = File::open(&tar_path).map_err(|e| CompilerError::io(&path_str, e))?;
    let bz = BzDecoder::new(BufReader::with_capacity(1 << 20, file));
    let mut archive = Archive::new(bz);

    let mut releases: HashMap<i64, RawStubRelease> = HashMap::with_capacity(300_000);
    let mut cdtocs: Vec<(i64, [u8; 20], u32)> = Vec::with_capacity(300_000);

    let entries = archive.entries().map_err(|e| CompilerError::Archive {
        path: path_str.clone(),
        message: e.to_string(),
    })?;

    for entry_res in entries {
        let entry = entry_res.map_err(|e| CompilerError::Archive {
            path: path_str.clone(),
            message: e.to_string(),
        })?;
        let entry_path = entry
            .path()
            .map_err(|e| CompilerError::Archive {
                path: path_str.clone(),
                message: e.to_string(),
            })?
            .to_string_lossy()
            .into_owned();

        if entry_path == "mbdump/release_raw" {
            let reader = BufReader::with_capacity(1 << 20, entry);
            for line_res in reader.lines() {
                let line = line_res.map_err(|e| CompilerError::io(&path_str, e))?;
                let cols: Vec<&str> = line.split('\t').collect();
                if cols.len() < 9 {
                    continue;
                }
                let Ok(rid) = cols[0].parse::<i64>() else {
                    continue;
                };
                let title = unescape_pg_copy_field(cols[1]).unwrap_or_default();
                let artist = unescape_pg_copy_field(cols[2]).unwrap_or_default();
                let lookup_count = cols[5].parse::<u32>().unwrap_or(0);
                let barcode =
                    unescape_pg_copy_field(cols[8]).and_then(|raw| normalize_barcode(&raw));
                releases.insert(
                    rid,
                    RawStubRelease {
                        artist,
                        title,
                        barcode,
                        lookup_count,
                    },
                );
            }
        } else if entry_path == "mbdump/cdtoc_raw" {
            let reader = BufReader::with_capacity(1 << 20, entry);
            for line_res in reader.lines() {
                let line = line_res.map_err(|e| CompilerError::io(&path_str, e))?;
                let cols: Vec<&str> = line.split('\t').collect();
                if cols.len() < 4 {
                    continue;
                }
                let Ok(rid) = cols[1].parse::<i64>() else {
                    continue;
                };
                let Ok(key20) = decode_discid(cols[2].trim()) else {
                    continue;
                };
                let tc = cols[3].parse::<u32>().unwrap_or(0);
                cdtocs.push((rid, key20, tc));
            }
        }
    }

    // Deduplicate multiple stubs per DiscID deterministically:
    // highest lookup_count, then lowest release_id.
    let mut best: HashMap<[u8; 20], (u32, i64, CdStubRecord)> =
        HashMap::with_capacity(cdtocs.len());
    for (rid, key20, tc) in cdtocs {
        let Some(rel) = releases.get(&rid) else {
            continue;
        };
        let replace = match best.get(&key20) {
            None => true,
            Some((prev_cnt, prev_rid, _)) => {
                rel.lookup_count > *prev_cnt || (rel.lookup_count == *prev_cnt && rid < *prev_rid)
            }
        };
        if replace {
            best.insert(
                key20,
                (
                    rel.lookup_count,
                    rid,
                    CdStubRecord {
                        a: rel.artist.clone(),
                        t: rel.title.clone(),
                        bc: rel.barcode.clone(),
                        tc: (tc > 0).then_some(tc),
                    },
                ),
            );
        }
    }

    let mut part = NamespacePartitioner::create(NamespaceId::IdCdStubs, work_dir, None)?;
    let mut census = CorpusCensus::default();

    for (key20, (_, _, rec)) in best {
        observe_cdstub_census(&mut census, &rec);
        let body = serde_json::to_vec(&rec).map_err(|e| CompilerError::Json(e.to_string()))?;
        part.push(&key20, &body)?;
    }

    part.finalize(out_dir, gen_id, zstd_level, blob_store, census)
}

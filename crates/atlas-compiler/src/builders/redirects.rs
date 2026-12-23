use std::path::Path;

use atlas_format::caps::CorpusCensus;
use atlas_format::dur_ds::format_uuid_bytes;
use atlas_format::manifest::NamespaceMeta;
use atlas_format::records::RedirectRecord;
use atlas_format::registry::NamespaceId;

use crate::builders::derived_links::DerivedLinksMap;
use crate::census::{NamespaceStats, observe_redirect_census};
use crate::error::CompilerError;
use crate::lookups::SharedLookups;
use crate::pg::PgClient;
use crate::shard_writer::{BlobStore, NamespacePartitioner};

/// Compile `redirects` (`0x0009`, 16,384 shards):
/// - `r:<rel_uuid>` -> `{"rg":"<rg_uuid>","dc_m?":<u32>,"dc_r?":<u32>}`
/// - `dm:<mid>` -> `{"to":"m:<rg_uuid>"}`
/// - `dr:<rid>` -> `{"to":"m:<rg_uuid>"}`
/// - `da:<aid>` -> `{"to":"a:<artist_uuid>"}`
#[allow(clippy::too_many_arguments)]
pub fn build_redirects(
    pg: &PgClient,
    lookups: &SharedLookups,
    derived_links: &DerivedLinksMap,
    out_dir: &Path,
    work_dir: &Path,
    gen_id: &str,
    zstd_level: i32,
    blob_store: &BlobStore,
) -> Result<(NamespaceMeta, NamespaceStats, CorpusCensus), CompilerError> {
    build_redirects_with_shards(
        pg,
        lookups,
        derived_links,
        out_dir,
        work_dir,
        gen_id,
        zstd_level,
        blob_store,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_redirects_with_shards(
    pg: &PgClient,
    lookups: &SharedLookups,
    derived_links: &DerivedLinksMap,
    out_dir: &Path,
    work_dir: &Path,
    gen_id: &str,
    zstd_level: i32,
    blob_store: &BlobStore,
    n_shards_override: Option<u32>,
) -> Result<(NamespaceMeta, NamespaceStats, CorpusCensus), CompilerError> {
    let mut part =
        NamespacePartitioner::create(NamespaceId::Redirects, work_dir, n_shards_override)?;
    let mut census = CorpusCensus::default();

    // 1. MusicBrainz release UUID -> release group UUID (+ optional Discogs IDs).
    pg.stream_copy(
        "redirects.mb_release",
        "SELECT r.id, r.gid::text, r.release_group, rg.gid::text \
         FROM mb.release r \
         JOIN mb.release_group rg ON rg.id = r.release_group",
        |row| {
            let rel_id = row.req_i32(0, "mb.release")?;
            let rel_gid = row.req_str(1, "mb.release")?.to_ascii_lowercase();
            let rg_id = row.req_i32(2, "mb.release")?;
            let rg_gid = row.req_str(3, "mb.release")?.to_ascii_lowercase();
            let dc_m = lookups.mb_rg_id_to_dc_master.get(&rg_id).copied();
            let dc_r = lookups.mb_rel_id_to_dc_rel.get(&rel_id).copied();
            let rec = RedirectRecord {
                rg: Some(rg_gid),
                to: None,
                dc_m,
                dc_r,
            };
            observe_redirect_census(&mut census, &rec);
            let body = serde_json::to_vec(&rec).map_err(|e| CompilerError::Json(e.to_string()))?;
            let key = format!("r:{rel_gid}");
            part.push(key.as_bytes(), &body)
        },
    )?;

    // 2. Discogs master -> MB release group (crosswalk + derived links).
    for (&mid, rg_bytes) in &lookups.dc_master_to_rg_gid {
        let rg_gid = format_uuid_bytes(rg_bytes);
        let rec = RedirectRecord {
            rg: None,
            to: Some(format!("m:{rg_gid}")),
            dc_m: None,
            dc_r: None,
        };
        observe_redirect_census(&mut census, &rec);
        let body = serde_json::to_vec(&rec).map_err(|e| CompilerError::Json(e.to_string()))?;
        let key = format!("dm:{mid}");
        part.push(key.as_bytes(), &body)?;
    }
    for (&mid, mb_key) in &derived_links.dc_master_to_mb_key {
        if lookups.dc_master_to_rg_gid.contains_key(&mid) {
            continue;
        }
        let rec = RedirectRecord {
            rg: None,
            to: Some(mb_key.clone()),
            dc_m: None,
            dc_r: None,
        };
        observe_redirect_census(&mut census, &rec);
        let body = serde_json::to_vec(&rec).map_err(|e| CompilerError::Json(e.to_string()))?;
        let key = format!("dm:{mid}");
        part.push(key.as_bytes(), &body)?;
    }

    // 3. Discogs release -> MB release group (crosswalk + derived links).
    for &dc_rid in lookups.dc_rel_to_mb_rel_id.keys() {
        if let Some(rg_bytes) = lookups.dc_rel_to_rg_gid(dc_rid) {
            let rg_gid = format_uuid_bytes(&rg_bytes);
            let rec = RedirectRecord {
                rg: None,
                to: Some(format!("m:{rg_gid}")),
                dc_m: None,
                dc_r: None,
            };
            observe_redirect_census(&mut census, &rec);
            let body = serde_json::to_vec(&rec).map_err(|e| CompilerError::Json(e.to_string()))?;
            let key = format!("dr:{dc_rid}");
            part.push(key.as_bytes(), &body)?;
        }
    }
    for (&dc_rid, mb_key) in &derived_links.dc_rel_to_mb_key {
        if lookups.dc_rel_to_mb_rel_id.contains_key(&dc_rid) {
            continue;
        }
        let rec = RedirectRecord {
            rg: None,
            to: Some(mb_key.clone()),
            dc_m: None,
            dc_r: None,
        };
        observe_redirect_census(&mut census, &rec);
        let body = serde_json::to_vec(&rec).map_err(|e| CompilerError::Json(e.to_string()))?;
        let key = format!("dr:{dc_rid}");
        part.push(key.as_bytes(), &body)?;
    }

    // 4. Discogs artist -> MB artist.
    for (&dc_aid, mb_bytes) in &lookups.dc_artist_to_mb_gid {
        let agid = format_uuid_bytes(mb_bytes);
        let rec = RedirectRecord {
            rg: None,
            to: Some(format!("a:{agid}")),
            dc_m: None,
            dc_r: None,
        };
        observe_redirect_census(&mut census, &rec);
        let body = serde_json::to_vec(&rec).map_err(|e| CompilerError::Json(e.to_string()))?;
        let key = format!("da:{dc_aid}");
        part.push(key.as_bytes(), &body)?;
    }

    part.finalize(out_dir, gen_id, zstd_level, blob_store, census)
}

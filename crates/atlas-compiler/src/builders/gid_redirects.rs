use std::collections::HashMap;
use std::path::Path;

use atlas_format::caps::CorpusCensus;
use atlas_format::manifest::NamespaceMeta;
use atlas_format::records::GidRedirectRecord;
use atlas_format::registry::NamespaceId;

use crate::census::{NamespaceStats, observe_gid_redirect_census};
use crate::error::CompilerError;
use crate::parquet_io::{for_each_parquet_row, resolve_parquet_files, row_opt_i32, row_opt_string};
use crate::pg::PgClient;
use crate::shard_writer::{BlobStore, NamespacePartitioner};

const TABLES: &[(&str, &str, &str)] = &[
    ("artist_gid_redirect", "a:", "mb.artist"),
    ("release_gid_redirect", "r:", "mb.release"),
    ("release_group_gid_redirect", "g:", "mb.release_group"),
];

/// Compile `gid_redirects` (`0x000A`, 4,096 shards) from the 3 MusicBrainz
/// `*_gid_redirect` Parquet tables resolved against live PostgreSQL canonical GIDs.
pub fn build_gid_redirects(
    pg: &PgClient,
    id_inputs_dir: &Path,
    out_dir: &Path,
    work_dir: &Path,
    gen_id: &str,
    zstd_level: i32,
    blob_store: &BlobStore,
) -> Result<(NamespaceMeta, NamespaceStats, CorpusCensus), CompilerError> {
    let mut part = NamespacePartitioner::create(NamespaceId::GidRedirects, work_dir, None)?;
    let mut census = CorpusCensus::default();

    for &(table_name, prefix, pg_table) in TABLES {
        let files = resolve_parquet_files(id_inputs_dir, table_name)?;
        let mut by_new_id: HashMap<i32, Vec<String>> = HashMap::new();
        for_each_parquet_row(&files, &["gid", "new_id"], |row| {
            if let (Some(old_gid), Some(new_id)) = (row_opt_string(row, 0), row_opt_i32(row, 1)) {
                let norm = old_gid.trim().to_ascii_lowercase();
                if !norm.is_empty() {
                    by_new_id.entry(new_id).or_default().push(norm);
                }
            }
            Ok(())
        })?;

        let sql = format!("SELECT id, gid::text FROM {pg_table}");
        pg.stream_copy(pg_table, &sql, |row| {
            let id = row.req_i32(0, pg_table)?;
            let Some(old_gids) = by_new_id.get(&id) else {
                return Ok(());
            };
            let canon = row.req_str(1, pg_table)?.to_ascii_lowercase();
            let rec = GidRedirectRecord { to: canon };
            observe_gid_redirect_census(&mut census, &rec);
            let body = serde_json::to_vec(&rec).map_err(|e| CompilerError::Json(e.to_string()))?;
            for old_gid in old_gids {
                if old_gid != &rec.to {
                    let key = format!("{prefix}{old_gid}");
                    part.push(key.as_bytes(), &body)?;
                }
            }
            Ok(())
        })?;
    }

    part.finalize(out_dir, gen_id, zstd_level, blob_store, census)
}

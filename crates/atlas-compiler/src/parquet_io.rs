use std::fs::{self, File};
use std::path::{Path, PathBuf};

use parquet::file::reader::{FileReader, SerializedFileReader};
use parquet::record::{Field, Row};
use parquet::schema::types::Type;

use crate::error::CompilerError;

/// Resolve all `.parquet` files for `table` under `base_dir`, supporting both
/// multi-part directories (`<base>/<table>/*.parquet`) and flat files
/// (`<base>/<table>.parquet`).
pub fn resolve_parquet_files(base_dir: &Path, table: &str) -> Result<Vec<PathBuf>, CompilerError> {
    let sub_dir = base_dir.join(table);
    if sub_dir.is_dir() {
        let mut files = Vec::new();
        let entries = fs::read_dir(&sub_dir)
            .map_err(|e| CompilerError::io(sub_dir.display().to_string(), e))?;
        for entry in entries {
            let entry = entry.map_err(|e| CompilerError::io(sub_dir.display().to_string(), e))?;
            let path = entry.path();
            if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("parquet") {
                files.push(path);
            }
        }
        files.sort();
        if !files.is_empty() {
            return Ok(files);
        }
    }

    let flat = base_dir.join(format!("{table}.parquet"));
    if flat.is_file() {
        return Ok(vec![flat]);
    }

    Err(CompilerError::Parquet {
        path: base_dir.display().to_string(),
        message: format!("no Parquet files found for table '{table}'"),
    })
}

/// Stream rows from all Parquet files for `table`, projecting strictly the
/// requested `wanted_cols` to minimize I/O and memory overhead.
pub fn for_each_parquet_row<F>(
    files: &[PathBuf],
    wanted_cols: &[&str],
    mut on_row: F,
) -> Result<u64, CompilerError>
where
    F: FnMut(&Row) -> Result<(), CompilerError>,
{
    let mut total = 0u64;
    for path in files {
        let path_str = path.display().to_string();
        let file = File::open(path).map_err(|e| CompilerError::io(&path_str, e))?;
        let reader = SerializedFileReader::new(file).map_err(|e| CompilerError::Parquet {
            path: path_str.clone(),
            message: e.to_string(),
        })?;

        let schema = reader.metadata().file_metadata().schema();
        let mut proj_fields = Vec::with_capacity(wanted_cols.len());
        for &col_name in wanted_cols {
            let found = schema
                .get_fields()
                .iter()
                .find(|f| f.name() == col_name)
                .cloned()
                .ok_or_else(|| CompilerError::Parquet {
                    path: path_str.clone(),
                    message: format!("column '{col_name}' not found in schema"),
                })?;
            proj_fields.push(found);
        }
        let projection = Type::group_type_builder(schema.name())
            .with_fields(proj_fields)
            .build()
            .map_err(|e| CompilerError::Parquet {
                path: path_str.clone(),
                message: e.to_string(),
            })?;

        let iter = reader
            .get_row_iter(Some(projection))
            .map_err(|e| CompilerError::Parquet {
                path: path_str.clone(),
                message: e.to_string(),
            })?;
        for row_res in iter {
            let row = row_res.map_err(|e| CompilerError::Parquet {
                path: path_str.clone(),
                message: e.to_string(),
            })?;
            on_row(&row)?;
            total += 1;
        }
    }
    Ok(total)
}

/// Extract an optional `i32` from a projected Parquet `Row` at column index `idx`.
pub fn row_opt_i32(row: &Row, idx: usize) -> Option<i32> {
    let field = row.get_column_iter().nth(idx)?.1;
    match field {
        Field::Int(v) => Some(*v),
        Field::Long(v) => i32::try_from(*v).ok(),
        Field::Short(v) => Some(i32::from(*v)),
        Field::Byte(v) => Some(i32::from(*v)),
        Field::UInt(v) => i32::try_from(*v).ok(),
        Field::ULong(v) => i32::try_from(*v).ok(),
        _ => None,
    }
}

/// Extract an optional `String` from a projected Parquet `Row` at column index `idx`.
pub fn row_opt_string(row: &Row, idx: usize) -> Option<String> {
    let field = row.get_column_iter().nth(idx)?.1;
    match field {
        Field::Str(s) => Some(s.clone()),
        Field::Bytes(b) => std::str::from_utf8(b.data()).ok().map(ToOwned::to_owned),
        _ => None,
    }
}

/// Extract an optional `bool` from a projected Parquet `Row` at column index `idx`.
pub fn row_opt_bool(row: &Row, idx: usize) -> Option<bool> {
    let field = row.get_column_iter().nth(idx)?.1;
    match field {
        Field::Bool(v) => Some(*v),
        _ => None,
    }
}

/// Returns `true` if `base_dir` contains one or more `.parquet` files for `table`.
pub fn parquet_has_table(base_dir: &Path, table: &str) -> bool {
    resolve_parquet_files(base_dir, table).is_ok()
}

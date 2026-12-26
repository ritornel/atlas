use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};
use std::thread;

use crate::error::CompilerError;

/// Goes before a query, and holds for its session.
const PREFER_HASH_JOINS: &str =
    "SET enable_nestloop = off; SET enable_mergejoin = off; SET work_mem = '1GB'; ";

/// Streaming PostgreSQL client backed by the `psql` CLI subprocess using
/// `COPY (<sql>) TO STDOUT (FORMAT text)`.
#[derive(Debug, Clone)]
pub struct PgClient {
    psql_cmd: String,
}

/// One decoded row from a PostgreSQL `COPY ... TO STDOUT (FORMAT text)` stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgRow {
    fields: Vec<Option<String>>,
}

impl PgRow {
    pub fn len(&self) -> usize {
        self.fields.len()
    }

    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    pub fn opt_str(&self, idx: usize) -> Option<&str> {
        self.fields.get(idx).and_then(|v| v.as_deref())
    }

    pub fn str_or_empty(&self, idx: usize) -> &str {
        self.opt_str(idx).unwrap_or("")
    }

    pub fn req_str(&self, idx: usize, hint: &str) -> Result<&str, CompilerError> {
        self.opt_str(idx).ok_or_else(|| CompilerError::Pg {
            hint: hint.to_owned(),
            message: format!("missing or NULL required column {idx}"),
        })
    }

    pub fn opt_i32(&self, idx: usize) -> Option<i32> {
        self.opt_str(idx)?.parse::<i32>().ok()
    }

    pub fn req_i32(&self, idx: usize, hint: &str) -> Result<i32, CompilerError> {
        let s = self.req_str(idx, hint)?;
        s.parse::<i32>().map_err(|e| CompilerError::Pg {
            hint: hint.to_owned(),
            message: format!("invalid i32 in col {idx} ('{s}'): {e}"),
        })
    }

    pub fn opt_u32(&self, idx: usize) -> Option<u32> {
        self.opt_str(idx)?.parse::<u32>().ok()
    }

    pub fn req_u32(&self, idx: usize, hint: &str) -> Result<u32, CompilerError> {
        let s = self.req_str(idx, hint)?;
        s.parse::<u32>().map_err(|e| CompilerError::Pg {
            hint: hint.to_owned(),
            message: format!("invalid u32 in col {idx} ('{s}'): {e}"),
        })
    }

    pub fn opt_bool(&self, idx: usize) -> Option<bool> {
        match self.opt_str(idx)? {
            "t" | "true" | "1" => Some(true),
            "f" | "false" | "0" => Some(false),
            _ => None,
        }
    }
}

impl PgClient {
    pub fn new(psql_cmd: impl Into<String>) -> Self {
        Self {
            psql_cmd: psql_cmd.into(),
        }
    }

    pub fn psql_cmd(&self) -> &str {
        &self.psql_cmd
    }

    /// Execute `COPY (<query>) TO STDOUT (FORMAT text)` via `psql` and stream
    /// every decoded row to `on_row`.
    pub fn stream_copy<F>(&self, hint: &str, query: &str, on_row: F) -> Result<u64, CompilerError>
    where
        F: FnMut(&PgRow) -> Result<(), CompilerError>,
    {
        self.stream_copy_with("", hint, query, on_row)
    }

    /// [`Self::stream_copy`] for a query that looks up a row of `mb.recording` for each of its
    /// own. PostgreSQL would go through an index, which reads that table in random order and
    /// takes many times as long as hashing it whole.
    pub fn stream_copy_hashed<F>(
        &self,
        hint: &str,
        query: &str,
        on_row: F,
    ) -> Result<u64, CompilerError>
    where
        F: FnMut(&PgRow) -> Result<(), CompilerError>,
    {
        self.stream_copy_with(PREFER_HASH_JOINS, hint, query, on_row)
    }

    fn stream_copy_with<F>(
        &self,
        settings: &str,
        hint: &str,
        query: &str,
        mut on_row: F,
    ) -> Result<u64, CompilerError>
    where
        F: FnMut(&PgRow) -> Result<(), CompilerError>,
    {
        let copy_cmd = format!("{settings}COPY ({query}) TO STDOUT (FORMAT text)");
        let mut child = Command::new(&self.psql_cmd)
            .args([
                "-X",
                "-q",
                "-v",
                "ON_ERROR_STOP=1",
                "-P",
                "pager=off",
                "-c",
                &copy_cmd,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| CompilerError::Pg {
                hint: hint.to_owned(),
                message: format!("failed to spawn '{}': {e}", self.psql_cmd),
            })?;

        let stdout = child.stdout.take().ok_or_else(|| CompilerError::Pg {
            hint: hint.to_owned(),
            message: "psql stdout pipe unavailable".into(),
        })?;
        let stderr = child.stderr.take().ok_or_else(|| CompilerError::Pg {
            hint: hint.to_owned(),
            message: "psql stderr pipe unavailable".into(),
        })?;

        let stderr_handle = thread::spawn(move || {
            let mut err_buf = String::new();
            let mut r = BufReader::new(stderr);
            let _ = r.read_to_string(&mut err_buf);
            err_buf
        });

        let mut reader = BufReader::with_capacity(1 << 20, stdout);
        let mut line = String::with_capacity(512);
        let mut rows = 0u64;
        let mut cb_err: Option<CompilerError> = None;

        loop {
            line.clear();
            let n = reader.read_line(&mut line).map_err(|e| CompilerError::Pg {
                hint: hint.to_owned(),
                message: format!("reading psql stdout: {e}"),
            })?;
            if n == 0 {
                break;
            }
            let trimmed = strip_line_ending(&line);
            let row = parse_pg_copy_text_line(trimmed);
            if let Err(e) = on_row(&row) {
                cb_err = Some(e);
                break;
            }
            rows += 1;
        }

        drop(reader);
        if cb_err.is_some() {
            let _ = child.kill();
        }
        let status = child.wait().map_err(|e| CompilerError::Pg {
            hint: hint.to_owned(),
            message: format!("waiting for psql: {e}"),
        })?;
        let stderr_text = stderr_handle.join().unwrap_or_default();

        if let Some(err) = cb_err {
            return Err(err);
        }
        if !status.success() {
            return Err(CompilerError::Pg {
                hint: hint.to_owned(),
                message: format!("psql exited with status {status}: {}", stderr_text.trim()),
            });
        }
        Ok(rows)
    }
}

fn strip_line_ending(line: &str) -> &str {
    let s = line.strip_suffix('\n').unwrap_or(line);
    s.strip_suffix('\r').unwrap_or(s)
}

/// Parse one line of PostgreSQL `COPY ... FORMAT text` output into unescaped
/// optional columns (`\N` -> `None`).
pub fn parse_pg_copy_text_line(line: &str) -> PgRow {
    let fields = line.split('\t').map(unescape_pg_copy_field).collect();
    PgRow { fields }
}

/// Unescape one PostgreSQL `COPY ... FORMAT text` field.
///
/// Maps `\N` to `None`, and unescapes `\t`, `\n`, `\r`, `\\`, `\b`, `\f`, `\v`,
/// as well as octal (`\ooo`) and hex (`\xHH`) escapes emitted by PostgreSQL.
pub fn unescape_pg_copy_field(raw: &str) -> Option<String> {
    if raw == r"\N" {
        return None;
    }
    if !raw.as_bytes().contains(&b'\\') {
        return Some(raw.to_owned());
    }

    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            match next {
                b'b' => {
                    out.push(0x08);
                    i += 2;
                }
                b'f' => {
                    out.push(0x0C);
                    i += 2;
                }
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 2;
                }
                b't' => {
                    out.push(b'\t');
                    i += 2;
                }
                b'v' => {
                    out.push(0x0B);
                    i += 2;
                }
                b'\\' => {
                    out.push(b'\\');
                    i += 2;
                }
                b'0'..=b'7' => {
                    let mut val = u32::from(next - b'0');
                    let mut consumed = 2;
                    while consumed < 4 && i + consumed < bytes.len() {
                        let d = bytes[i + consumed];
                        if (b'0'..=b'7').contains(&d) {
                            val = (val << 3) | u32::from(d - b'0');
                            consumed += 1;
                        } else {
                            break;
                        }
                    }
                    out.push((val & 0xFF) as u8);
                    i += consumed;
                }
                b'x' => {
                    let mut val = 0u32;
                    let mut digits = 0usize;
                    while digits < 2 && i + 2 + digits < bytes.len() {
                        if let Some(h) = hex_val(bytes[i + 2 + digits]) {
                            val = (val << 4) | h;
                            digits += 1;
                        } else {
                            break;
                        }
                    }
                    if digits > 0 {
                        out.push((val & 0xFF) as u8);
                        i += 2 + digits;
                    } else {
                        out.push(b'x');
                        i += 2;
                    }
                }
                other => {
                    out.push(other);
                    i += 2;
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

const fn hex_val(b: u8) -> Option<u32> {
    match b {
        b'0'..=b'9' => Some((b - b'0') as u32),
        b'a'..=b'f' => Some((b - b'a' + 10) as u32),
        b'A'..=b'F' => Some((b - b'A' + 10) as u32),
        _ => None,
    }
}

/// Parse a PostgreSQL text array literal such as `{Rock,"Post-Rock, Ambient"}`
/// into a `Vec<String>`, dropping unquoted `NULL` entries.
pub fn parse_pg_text_array(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        return Vec::new();
    }
    let inner = trimmed
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(trimmed);
    if inner.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut was_quoted = false;
    let mut escaped = false;

    for ch in inner.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
        } else if ch == '\\' && in_quotes {
            escaped = true;
        } else if ch == '"' {
            in_quotes = !in_quotes;
            was_quoted = true;
        } else if ch == ',' && !in_quotes {
            if was_quoted || cur != "NULL" {
                out.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
            was_quoted = false;
        } else {
            cur.push(ch);
        }
    }
    if was_quoted || cur != "NULL" {
        out.push(cur);
    }
    out
}

/// Parse a PostgreSQL integer array literal such as `{120000,245000}` into `Vec<i64>`.
pub fn parse_pg_i64_array(raw: &str) -> Vec<i64> {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(trimmed);
    if inner.is_empty() {
        return Vec::new();
    }
    inner
        .split(',')
        .filter_map(|part| part.trim().parse::<i64>().ok())
        .collect()
}

/// Strictly parse a complete PostgreSQL non-negative integer array literal
/// (`{120000,245000}`) into `Option<Vec<i64>>`.
///
/// Returns `None` if the literal is missing braces or if ANY element is `NULL`,
/// empty, negative, or unparseable (never silently dropping `NULL` elements and
/// shrinking the element count).
pub fn parse_pg_complete_i64_array(raw: &str) -> Option<Vec<i64>> {
    let trimmed = raw.trim();
    let inner = trimmed.strip_prefix('{')?.strip_suffix('}')?;
    if inner.is_empty() {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    for part in inner.split(',') {
        let elem = part.trim();
        if elem.is_empty() || elem.eq_ignore_ascii_case("NULL") {
            return None;
        }
        let val = elem.parse::<i64>().ok()?;
        if val < 0 {
            return None;
        }
        out.push(val);
    }
    Some(out)
}

/// Parse a PostgreSQL integer array literal into `Vec<u32>`.
pub fn parse_pg_u32_array(raw: &str) -> Vec<u32> {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(trimmed);
    if inner.is_empty() {
        return Vec::new();
    }
    inner
        .split(',')
        .filter_map(|part| part.trim().parse::<u32>().ok())
        .collect()
}

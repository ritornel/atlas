//! Compares two builds record by record, and lists the links of one. Both read every shard
//! through the reader, so its proof is checked on the way.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

use atlas_format::records::{AlbumRecord, RedirectRecord};
use atlas_format::registry::NamespaceId;
use atlas_format::shard::{RecordKind, parse_overflow_stub, parse_shard_records};
use rayon::prelude::*;
use serde_json::Value;

use crate::{OfflineArchive, ReaderError};

/// Shards read at a time. Their lines are written in the order of the shards.
const BATCH: u32 = 4_096;

/// What changed in one namespace.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NamespaceDiff {
    pub shards: u64,
    pub same_shards: u64,
    pub old_records: u64,
    pub new_records: u64,
    pub changed: u64,
    pub added: u64,
    pub removed: u64,
    /// Bytes of the shards on disk, without those of overflow blobs.
    pub old_wire_bytes: u64,
    pub new_wire_bytes: u64,
}

impl NamespaceDiff {
    fn add(&mut self, other: &Self) {
        self.shards += other.shards;
        self.same_shards += other.same_shards;
        self.old_records += other.old_records;
        self.new_records += other.new_records;
        self.changed += other.changed;
        self.added += other.added;
        self.removed += other.removed;
        self.old_wire_bytes += other.old_wire_bytes;
        self.new_wire_bytes += other.new_wire_bytes;
    }
}

type Records = BTreeMap<Vec<u8>, (RecordKind, Vec<u8>)>;

/// Compares all records of two builds. A namespace that only one of them has counts as empty
/// in the other. `diffs` gets a line for each record that
/// differs: namespace, key, `added`, `removed` or `changed`, and the top-level fields that
/// changed.
pub fn compare_archives(
    old: &OfflineArchive,
    new: &OfflineArchive,
    diffs: &mut impl Write,
) -> Result<Vec<(NamespaceId, NamespaceDiff)>, ReaderError> {
    writeln!(diffs, "namespace\tkey\tkind\tfields").map_err(output)?;
    let builds = [old, new].map(|build| build.manifest().known_namespaces());
    let namespaces: BTreeSet<NamespaceId> = builds.iter().flatten().map(|(ns, _)| *ns).collect();
    let mut out = Vec::new();
    for ns in namespaces {
        let shards = [old, new].map(|build| build.manifest().namespace(ns).map(|m| m.n_shards));
        let n_shards = match shards {
            [Some(a), Some(b)] if a != b => {
                return Err(ReaderError::DifferentShards(ns.path().to_string()));
            }
            [a, b] => a.or(b).unwrap_or_default(),
        };
        let mut total = NamespaceDiff::default();
        for_each_shard(
            n_shards,
            diffs,
            |sid| compare_shard(old, new, ns, sid),
            |d| {
                total.add(d);
            },
        )?;
        out.push((ns, total));
    }
    Ok(out)
}

fn compare_shard(
    old: &OfflineArchive,
    new: &OfflineArchive,
    ns: NamespaceId,
    sid: u32,
) -> Result<(String, NamespaceDiff), ReaderError> {
    let (old_raw, old_wire) = shard(old, ns, sid)?;
    let (new_raw, new_wire) = shard(new, ns, sid)?;
    let (a, b) = (
        records(old, ns, sid, &old_raw)?,
        records(new, ns, sid, &new_raw)?,
    );
    let mut diff = NamespaceDiff {
        shards: 1,
        same_shards: u64::from(old_raw == new_raw),
        old_records: a.len() as u64,
        new_records: b.len() as u64,
        old_wire_bytes: old_wire as u64,
        new_wire_bytes: new_wire as u64,
        ..NamespaceDiff::default()
    };
    let mut lines = String::new();
    if old_raw == new_raw {
        return Ok((lines, diff));
    }
    for key in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
        let (kind, fields) = match (a.get(key), b.get(key)) {
            (Some(x), Some(y)) if x == y => continue,
            (Some(x), Some(y)) => {
                diff.changed += 1;
                let fields = if ns == NamespaceId::IdDurDs {
                    String::new()
                } else {
                    changed_fields(&json(old, x)?, &json(new, y)?)
                };
                ("changed", fields)
            }
            (None, _) => {
                diff.added += 1;
                ("added", String::new())
            }
            (_, None) => {
                diff.removed += 1;
                ("removed", String::new())
            }
        };
        lines += &format!("{}\t{}\t{kind}\t{fields}\n", ns.path(), printable(key));
    }
    Ok((lines, diff))
}

/// Lists what ties the albums of a build to Discogs. `albums` gets each MusicBrainz album with
/// its master and the entry of its derived link; `redirects` each Discogs entry whose address
/// opens an album, and that album.
pub fn list_links(
    archive: &OfflineArchive,
    albums: &mut impl Write,
    redirects: &mut impl Write,
) -> Result<(), ReaderError> {
    let shards = |ns: NamespaceId| {
        let meta = archive.manifest().namespace(ns);
        meta.map(|m| m.n_shards)
            .ok_or_else(|| ReaderError::NamespaceAbsent(ns.path().to_string()))
    };

    writeln!(albums, "album\tmaster\tderived").map_err(output)?;
    let ns = NamespaceId::Albums;
    let album_lines = |sid| {
        let mut lines = String::new();
        for (key, record) in records(archive, ns, sid, &shard(archive, ns, sid)?.0)? {
            if key.starts_with(b"m:") {
                let album: AlbumRecord = parse(&body(archive, &record)?)?;
                let master = album.dc_m.map(|id| id.to_string()).unwrap_or_default();
                let derived = album.dl.map(|dl| dl.dc_id).unwrap_or_default();
                lines += &format!("{}\t{master}\t{derived}\n", printable(&key));
            }
        }
        Ok((lines, ()))
    };
    for_each_shard(shards(ns)?, albums, album_lines, |()| ())?;

    writeln!(redirects, "entry\talbum").map_err(output)?;
    let ns = NamespaceId::Redirects;
    let redirect_lines = |sid| {
        let mut lines = String::new();
        for (key, record) in records(archive, ns, sid, &shard(archive, ns, sid)?.0)? {
            if key.starts_with(b"dm:") || key.starts_with(b"dr:") {
                let redirect: RedirectRecord = parse(&body(archive, &record)?)?;
                let to = redirect.to.unwrap_or_default();
                lines += &format!("{}\t{to}\n", printable(&key));
            }
        }
        Ok((lines, ()))
    };
    for_each_shard(shards(ns)?, redirects, redirect_lines, |()| ())
}

fn for_each_shard<T: Send>(
    n_shards: u32,
    out: &mut impl Write,
    read: impl Fn(u32) -> Result<(String, T), ReaderError> + Sync,
    mut done: impl FnMut(&T),
) -> Result<(), ReaderError> {
    for first in (0..n_shards).step_by(BATCH as usize) {
        let batch: Vec<_> = (first..n_shards.min(first + BATCH))
            .into_par_iter()
            .map(&read)
            .collect::<Result<_, _>>()?;
        for (lines, value) in batch {
            out.write_all(lines.as_bytes()).map_err(output)?;
            done(&value);
        }
    }
    Ok(())
}

/// A shard's payload and its size on disk, or nothing if the build has no such namespace.
fn shard(
    archive: &OfflineArchive,
    ns: NamespaceId,
    sid: u32,
) -> Result<(Vec<u8>, usize), ReaderError> {
    if archive.has_namespace(ns) {
        archive.load_verified_shard(ns, sid)
    } else {
        Ok((Vec::new(), 0))
    }
}

fn records(
    archive: &OfflineArchive,
    ns: NamespaceId,
    sid: u32,
    payload: &[u8],
) -> Result<Records, ReaderError> {
    let place = archive.manifest().namespace(ns).map(|m| (sid, m.n_shards));
    Ok(parse_shard_records(payload, place)?
        .into_iter()
        .map(|r| (r.key.to_vec(), (r.kind, r.body.to_vec())))
        .collect())
}

fn body(
    archive: &OfflineArchive,
    (kind, body): &(RecordKind, Vec<u8>),
) -> Result<Vec<u8>, ReaderError> {
    match kind {
        RecordKind::Inline => Ok(body.clone()),
        RecordKind::Overflow => archive.resolve_overflow(&parse_overflow_stub(body)?),
    }
}

fn json(archive: &OfflineArchive, record: &(RecordKind, Vec<u8>)) -> Result<Value, ReaderError> {
    parse(&body(archive, record)?)
}

fn parse<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, ReaderError> {
    serde_json::from_slice(bytes)
        .map_err(|e| atlas_format::AtlasFormatError::InvalidJson(e.to_string()).into())
}

fn changed_fields(old: &Value, new: &Value) -> String {
    let (Some(old), Some(new)) = (old.as_object(), new.as_object()) else {
        return String::new();
    };
    let names: BTreeSet<&str> = old.keys().chain(new.keys()).map(String::as_str).collect();
    let changed = names.into_iter().filter(|&n| old.get(n) != new.get(n));
    changed.collect::<Vec<_>>().join(",")
}

/// A key as text on one line. DiscIDs are bytes, and a title key has a control character.
fn printable(key: &[u8]) -> String {
    match std::str::from_utf8(key) {
        Ok(text) => text.escape_debug().to_string(),
        Err(_) => hex::encode(key),
    }
}

fn output(source: std::io::Error) -> ReaderError {
    ReaderError::Io {
        path: "output".into(),
        source,
    }
}

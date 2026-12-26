use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use atlas_format::registry::shard_id;

use crate::error::CompilerError;
use crate::helpers::read_exact_or_clean_eof;

/// A bucket file of fragments. It is compressed because the fragments of a full build take
/// more than 39 GB as they are.
pub(crate) type FragWriter = BufWriter<zstd::Encoder<'static, File>>;

/// Starts a compressed frame at the end of `file`. A file may hold several, one after the
/// other: [`read_bucket_frags`] reads them as one stream.
pub(crate) fn frag_writer(file: File, path: &Path) -> Result<FragWriter, CompilerError> {
    let frame = zstd::Encoder::new(file, 1)
        .map_err(|e| CompilerError::io(path.display().to_string(), e))?;
    Ok(BufWriter::with_capacity(256 * 1024, frame))
}

/// Ends the frames of the bucket files `b000.bin`, `b001.bin` and so on in `dir`. One that is
/// only dropped cannot be read back.
pub(crate) fn finish_frag_writers(
    dir: &Path,
    writers: Vec<FragWriter>,
) -> Result<(), CompilerError> {
    for (b, w) in writers.into_iter().enumerate() {
        w.into_inner()
            .map_err(std::io::IntoInnerError::into_error)
            .and_then(zstd::Encoder::finish)
            .map_err(|e| {
                CompilerError::io(dir.join(format!("b{b:03}.bin")).display().to_string(), e)
            })?;
    }
    Ok(())
}

/// A fragment that is not in a bucket file yet: entity key, tag and payload.
pub(crate) type Frag = (String, u8, Vec<u8>);

/// Disk-backed `B`-bucket sink for compact binary fragments keyed by entity key
/// (`key -> shard_id(key, n_shards) / shards_per_bucket`).
#[expect(missing_debug_implementations, reason = "a zstd encoder has none")]
pub struct BucketFragSink {
    dir: PathBuf,
    n_shards: u32,
    n_buckets: usize,
    shards_per_bucket: u32,
    writers: Vec<FragWriter>,
}

impl BucketFragSink {
    pub fn create(dir: PathBuf, n_shards: u32, n_buckets: usize) -> Result<Self, CompilerError> {
        if dir.exists() {
            fs::remove_dir_all(&dir)
                .map_err(|e| CompilerError::io(dir.display().to_string(), e))?;
        }
        fs::create_dir_all(&dir).map_err(|e| CompilerError::io(dir.display().to_string(), e))?;
        let shards_per_bucket = n_shards / (n_buckets as u32);
        let mut writers = Vec::with_capacity(n_buckets);
        for b in 0..n_buckets {
            let p = dir.join(format!("b{b:03}.bin"));
            let f = File::create(&p).map_err(|e| CompilerError::io(p.display().to_string(), e))?;
            writers.push(frag_writer(f, &p)?);
        }
        Ok(Self {
            dir,
            n_shards,
            n_buckets,
            shards_per_bucket,
            writers,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn n_buckets(&self) -> usize {
        self.n_buckets
    }

    /// Write one `(entity_key, tag, payload)` fragment into its super-bucket file.
    pub fn push(&mut self, key: &str, tag: u8, payload: &[u8]) -> Result<(), CompilerError> {
        let sid = shard_id(key.as_bytes(), self.n_shards)?;
        let b = (sid / self.shards_per_bucket) as usize;
        let klen = u16::try_from(key.len()).map_err(|_| {
            CompilerError::InvalidArgs(format!("fragment key len {} overflows u16", key.len()))
        })?;
        let plen = u32::try_from(payload.len()).map_err(|_| {
            CompilerError::InvalidArgs(format!(
                "fragment payload len {} overflows u32",
                payload.len()
            ))
        })?;
        let w = &mut self.writers[b];
        let err_path = || self.dir.join(format!("b{b:03}.bin")).display().to_string();
        w.write_all(&sid.to_le_bytes())
            .map_err(|e| CompilerError::io(err_path(), e))?;
        w.write_all(&klen.to_le_bytes())
            .map_err(|e| CompilerError::io(err_path(), e))?;
        w.write_all(key.as_bytes())
            .map_err(|e| CompilerError::io(err_path(), e))?;
        w.write_all(&[tag])
            .map_err(|e| CompilerError::io(err_path(), e))?;
        w.write_all(&plen.to_le_bytes())
            .map_err(|e| CompilerError::io(err_path(), e))?;
        w.write_all(payload)
            .map_err(|e| CompilerError::io(err_path(), e))?;
        Ok(())
    }

    /// Finish all writers and return the directory path containing `b000.bin..`.
    pub fn finish(self) -> Result<PathBuf, CompilerError> {
        finish_frag_writers(&self.dir, self.writers)?;
        Ok(self.dir)
    }
}

/// Stream every `(sid, key, tag, payload)` record from bucket file `path`.
pub fn read_bucket_frags<F>(path: &Path, mut on_frag: F) -> Result<(), CompilerError>
where
    F: FnMut(u32, &str, u8, &[u8]) -> Result<(), CompilerError>,
{
    let path_str = path.display().to_string();
    let file = File::open(path).map_err(|e| CompilerError::io(&path_str, e))?;
    let dec = zstd::Decoder::new(file).map_err(|e| CompilerError::io(&path_str, e))?;
    let mut reader = BufReader::with_capacity(1 << 20, dec);
    let mut hdr = [0u8; 6];
    let mut tp = [0u8; 5];
    let mut key_buf = Vec::with_capacity(64);
    let mut pay_buf = Vec::with_capacity(512);

    loop {
        if !read_exact_or_clean_eof(&mut reader, &mut hdr)
            .map_err(|e| CompilerError::io(&path_str, e))?
        {
            break;
        }
        let sid = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let klen = u16::from_le_bytes([hdr[4], hdr[5]]) as usize;
        key_buf.resize(klen, 0);
        reader
            .read_exact(&mut key_buf)
            .map_err(|e| CompilerError::io(&path_str, e))?;
        reader
            .read_exact(&mut tp)
            .map_err(|e| CompilerError::io(&path_str, e))?;
        let tag = tp[0];
        let plen = u32::from_le_bytes([tp[1], tp[2], tp[3], tp[4]]) as usize;
        pay_buf.resize(plen, 0);
        reader
            .read_exact(&mut pay_buf)
            .map_err(|e| CompilerError::io(&path_str, e))?;

        let key_str = std::str::from_utf8(&key_buf).unwrap_or("");
        on_frag(sid, key_str, tag, &pay_buf)?;
    }
    Ok(())
}

// --- Tiny compact binary encoding/decoding helpers for hot fragment streams ---

#[inline]
pub fn put_u8(buf: &mut Vec<u8>, v: u8) {
    buf.push(v);
}

#[inline]
pub fn put_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

#[inline]
pub fn put_i32(buf: &mut Vec<u8>, v: i32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

#[inline]
pub fn put_str(buf: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(&bytes[..len as usize]);
}

#[inline]
pub fn get_u8(cur: &mut &[u8]) -> Option<u8> {
    let (&b, rest) = cur.split_first()?;
    *cur = rest;
    Some(b)
}

#[inline]
pub fn get_u32(cur: &mut &[u8]) -> Option<u32> {
    if cur.len() < 4 {
        return None;
    }
    let v = u32::from_le_bytes([cur[0], cur[1], cur[2], cur[3]]);
    *cur = &cur[4..];
    Some(v)
}

#[inline]
pub fn get_i32(cur: &mut &[u8]) -> Option<i32> {
    if cur.len() < 4 {
        return None;
    }
    let v = i32::from_le_bytes([cur[0], cur[1], cur[2], cur[3]]);
    *cur = &cur[4..];
    Some(v)
}

#[inline]
pub fn get_str<'a>(cur: &mut &'a [u8]) -> Option<&'a str> {
    let len = get_u32(cur)? as usize;
    if cur.len() < len {
        return None;
    }
    let slice = &cur[..len];
    *cur = &cur[len..];
    std::str::from_utf8(slice).ok()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// `albums` writes the fragments of people, and `people` adds its own to the same files.
    #[test]
    fn a_bucket_that_was_added_to_reads_back_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("frags");
        let mut sink = BucketFragSink::create(dir.clone(), 4, 1).unwrap();
        for i in 0..50_000u32 {
            sink.push(&format!("k{i}"), 1, &i.to_le_bytes()).unwrap();
        }
        sink.finish().unwrap();

        let path = dir.join("b000.bin");
        let file = File::options().append(true).open(&path).unwrap();
        let mut added = frag_writer(file, &path).unwrap();
        added
            .write_all(&[0, 0, 0, 0, 1, 0, b'z', 9, 2, 0, 0, 0, 7, 8])
            .unwrap();
        finish_frag_writers(&dir, vec![added]).unwrap();

        let mut read = Vec::new();
        read_bucket_frags(&path, |_, key, tag, payload| {
            read.push((key.to_owned(), tag, payload.to_vec()));
            Ok(())
        })
        .unwrap();
        assert_eq!(read.len(), 50_001);
        for (i, frag) in read[..50_000].iter().enumerate() {
            assert_eq!(
                *frag,
                (format!("k{i}"), 1, (i as u32).to_le_bytes().to_vec())
            );
        }
        assert_eq!(read[50_000], ("z".to_owned(), 9, vec![7, 8]));
    }
}

use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use atlas_format::AtlasFormatError;

use crate::ReaderError;

/// Parse and validate a local archive root URI or filesystem path.
///
/// Rejects `http://`, `https://`, any non-local `file://host/...` authority,
/// Windows UNC paths (`\\server\share`), decoded `//` or `\\` escapes, and NUL bytes.
pub fn parse_local_archive_uri(input: &str) -> Result<PathBuf, ReaderError> {
    if input.is_empty() || input.contains('\0') {
        return Err(ReaderError::UnsafePath(
            "archive path is empty or contains NUL".into(),
        ));
    }

    let trimmed = input.trim();
    if trimmed.starts_with(r"\\") || trimmed.starts_with("//") {
        return Err(ReaderError::UnsafePath(
            "UNC or network share paths are forbidden in offline_archive mode".into(),
        ));
    }

    if let Some(scheme_pos) = trimmed.find("://") {
        let scheme = &trimmed[..scheme_pos];
        if !scheme.eq_ignore_ascii_case("file") {
            return Err(ReaderError::UnsafePath(format!(
                "network or unsupported URI scheme '{scheme}://' forbidden in offline_archive mode"
            )));
        }
        let after_scheme = &trimmed[scheme_pos + 3..];
        if !after_scheme.starts_with('/') {
            return Err(ReaderError::UnsafePath(
                "non-local file:// authority forbidden; use file:///path or a local path".into(),
            ));
        }
        let decoded = percent_decode_path(after_scheme)?;
        if decoded.contains('\0')
            || decoded.starts_with("//")
            || decoded.starts_with(r"\\")
            || decoded.starts_with(r"/\")
        {
            return Err(ReaderError::UnsafePath(
                "decoded file:// URI contains NUL, double-slash, or UNC prefix".into(),
            ));
        }
        return Ok(PathBuf::from(decoded));
    }

    let path = PathBuf::from(trimmed);
    for comp in path.components() {
        if let Component::Prefix(prefix) = comp {
            let s = prefix.as_os_str().to_string_lossy();
            if s.starts_with(r"\\") {
                return Err(ReaderError::UnsafePath(
                    "UNC path prefix forbidden in offline_archive mode".into(),
                ));
            }
        }
    }
    Ok(path)
}

fn percent_decode_path(input: &str) -> Result<String, ReaderError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(ReaderError::UnsafePath("truncated percent escape".into()));
            }
            let hi = hex_nibble(bytes[i + 1])?;
            let lo = hex_nibble(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ReaderError::UnsafePath("non-UTF-8 file:// URI path".into()))
}

fn hex_nibble(b: u8) -> Result<u8, ReaderError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(ReaderError::UnsafePath("invalid percent hex digit".into())),
    }
}

/// Validate a slash-separated relative path inside the archive root.
///
/// Rejects empty segments, `.`, `..`, backslashes, NUL bytes, and leading or
/// trailing slashes.
pub fn validate_rel_segments(rel_path: &str) -> Result<Vec<&str>, ReaderError> {
    if rel_path.is_empty()
        || rel_path.starts_with('/')
        || rel_path.ends_with('/')
        || rel_path.contains('\\')
        || rel_path.contains('\0')
    {
        return Err(ReaderError::UnsafePath(format!(
            "invalid relative path '{rel_path}'"
        )));
    }
    let mut segments = Vec::new();
    for seg in rel_path.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains(':') {
            return Err(ReaderError::UnsafePath(format!(
                "invalid path segment '{seg}' in '{rel_path}'"
            )));
        }
        segments.push(seg);
    }
    Ok(segments)
}

/// Verified archive root directory handle.
///
/// On Unix, retains an open directory descriptor (`OwnedFd` opened with
/// `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`) and performs every
/// relative lookup strictly via chained `openat(..., O_NOFOLLOW | O_CLOEXEC)`
/// calls so directory replacement races cannot escape the archive root.
#[derive(Debug)]
pub struct SafeRoot {
    path: PathBuf,
    #[cfg(unix)]
    dir_fd: rustix::fd::OwnedFd,
}

impl SafeRoot {
    /// Validate and open `root` as a non-symlink directory handle.
    pub fn open(root: PathBuf) -> Result<Self, ReaderError> {
        let clean = strip_trailing_separators(&root);
        let meta = fs::symlink_metadata(&clean).map_err(|e| ReaderError::Io {
            path: clean.display().to_string(),
            source: e,
        })?;
        check_not_symlink_or_reparse(&meta, &clean)?;
        if !meta.file_type().is_dir() {
            return Err(ReaderError::UnsafeFileType(format!(
                "archive root '{}' is not a directory",
                clean.display()
            )));
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            use std::path::Component;

            use rustix::fs::{CWD, FileType, Mode, OFlags, fstat, openat};

            let expected_dev = meta.dev();
            let expected_ino = meta.ino();
            let canonical = fs::canonicalize(&clean).map_err(|e| ReaderError::Io {
                path: clean.display().to_string(),
                source: e,
            })?;
            let mut cur_fd = openat(
                CWD,
                "/",
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|e| map_rustix_error("/", e))?;
            for comp in canonical.components() {
                match comp {
                    Component::RootDir => {}
                    Component::Normal(seg) => {
                        let next_fd = openat(
                            &cur_fd,
                            seg,
                            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                            Mode::empty(),
                        )
                        .map_err(|e| map_rustix_error(&canonical.display().to_string(), e))?;
                        cur_fd = next_fd;
                    }
                    _ => {
                        return Err(ReaderError::UnsafePath(format!(
                            "unexpected path component in canonical root '{}'",
                            canonical.display()
                        )));
                    }
                }
            }
            let st = fstat(&cur_fd).map_err(|e| ReaderError::Io {
                path: clean.display().to_string(),
                source: std::io::Error::from(e),
            })?;
            if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
                return Err(ReaderError::UnsafeFileType(format!(
                    "archive root '{}' is not a directory",
                    clean.display()
                )));
            }
            if st.st_dev as u64 != expected_dev || st.st_ino as u64 != expected_ino {
                return Err(ReaderError::UnsafeFileType(format!(
                    "archive root '{}' changed identity during open",
                    clean.display()
                )));
            }
            Ok(Self {
                path: clean,
                dir_fd: cur_fd,
            })
        }

        #[cfg(not(unix))]
        {
            let _ = clean;
            Err(ReaderError::UnsafeFileType(
                "handle-relative archive containment is implemented for Unix only".into(),
            ))
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read a regular file strictly inside this root without following symlinks,
    /// without blocking on FIFOs, and enforcing `max_bytes`.
    pub fn read_regular_file_bounded(
        &self,
        rel_path: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, ReaderError> {
        let segments = validate_rel_segments(rel_path)?;
        let (file_seg, dir_segs) = segments
            .split_last()
            .ok_or_else(|| ReaderError::UnsafePath("empty relative path".into()))?;

        #[cfg(unix)]
        {
            use rustix::fd::AsFd;
            use rustix::fs::{FileType, Mode, OFlags, fstat, openat};

            let parent_owned = self.open_dir_chain(dir_segs, rel_path)?;
            let parent_fd = parent_owned
                .as_ref()
                .map_or(self.dir_fd.as_fd(), AsFd::as_fd);
            let leaf_fd = openat(
                parent_fd,
                *file_seg,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|e| map_rustix_error(rel_path, e))?;

            let st = fstat(&leaf_fd).map_err(|e| ReaderError::Io {
                path: rel_path.to_string(),
                source: std::io::Error::from(e),
            })?;
            if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
                return Err(ReaderError::UnsafeFileType(format!(
                    "'{rel_path}' is not a regular file (rejected FIFO, socket, device, or dir)"
                )));
            }
            let file_len = u64::try_from(st.st_size).unwrap_or(u64::MAX);
            if file_len > max_bytes as u64 {
                return Err(ReaderError::Format(AtlasFormatError::WireCapExceeded {
                    actual: usize::try_from(file_len).unwrap_or(usize::MAX),
                    max: max_bytes,
                }));
            }

            let file = fs::File::from(leaf_fd);
            read_file_bounded(file, file_len, max_bytes, rel_path)
        }

        #[cfg(not(unix))]
        {
            let mut cur = self.path.clone();
            for &dir_seg in dir_segs {
                cur.push(dir_seg);
                verify_directory_component_non_unix(&cur)?;
            }
            cur.push(file_seg);
            open_and_read_regular_file_non_unix(&cur, max_bytes)
        }
    }

    /// Check whether a regular file exists strictly inside this root (failing
    /// closed if any component along the path is a symlink).
    pub fn regular_file_exists_safe(&self, rel_path: &str) -> Result<bool, ReaderError> {
        let segments = validate_rel_segments(rel_path)?;
        let (file_seg, dir_segs) = segments
            .split_last()
            .ok_or_else(|| ReaderError::UnsafePath("empty relative path".into()))?;

        #[cfg(unix)]
        {
            use rustix::fd::AsFd;
            use rustix::fs::{AtFlags, FileType, Mode, OFlags, fstat, openat, statat};
            use rustix::io::Errno;

            let mut owned = None;
            for &dir_seg in dir_segs {
                let parent = owned.as_ref().map_or(self.dir_fd.as_fd(), AsFd::as_fd);
                match openat(
                    parent,
                    dir_seg,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                ) {
                    Ok(next) => {
                        let st = fstat(&next).map_err(|e| ReaderError::Io {
                            path: rel_path.to_string(),
                            source: std::io::Error::from(e),
                        })?;
                        if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
                            return Ok(false);
                        }
                        owned = Some(next);
                    }
                    Err(Errno::NOENT) | Err(Errno::NOTDIR) => return Ok(false),
                    Err(Errno::LOOP) => {
                        return Err(ReaderError::UnsafeFileType(format!(
                            "refused symlink component '{dir_seg}' in '{rel_path}'"
                        )));
                    }
                    Err(e) => {
                        return Err(ReaderError::Io {
                            path: rel_path.to_string(),
                            source: std::io::Error::from(e),
                        });
                    }
                }
            }

            let parent_fd = owned.as_ref().map_or(self.dir_fd.as_fd(), AsFd::as_fd);
            match statat(parent_fd, *file_seg, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) => match FileType::from_raw_mode(st.st_mode) {
                    FileType::Symlink => Err(ReaderError::UnsafeFileType(format!(
                        "refused symlink at '{rel_path}'"
                    ))),
                    FileType::RegularFile => Ok(true),
                    _ => Ok(false),
                },
                Err(Errno::NOENT) => Ok(false),
                Err(e) => Err(ReaderError::Io {
                    path: rel_path.to_string(),
                    source: std::io::Error::from(e),
                }),
            }
        }

        #[cfg(not(unix))]
        {
            let mut cur = self.path.clone();
            for &dir_seg in dir_segs {
                cur.push(dir_seg);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        check_not_symlink_or_reparse(&meta, &cur)?;
                        if !meta.file_type().is_dir() {
                            return Ok(false);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                    Err(e) => {
                        return Err(ReaderError::Io {
                            path: cur.display().to_string(),
                            source: e,
                        });
                    }
                }
            }
            cur.push(file_seg);
            match fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    check_not_symlink_or_reparse(&meta, &cur)?;
                    Ok(meta.file_type().is_file())
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(ReaderError::Io {
                    path: cur.display().to_string(),
                    source: e,
                }),
            }
        }
    }

    /// List direct child entry names of a non-symlink subdirectory inside this root.
    pub fn list_dir_entries_safe(&self, rel_dir: &str) -> Result<Vec<String>, ReaderError> {
        let segments = validate_rel_segments(rel_dir)?;

        #[cfg(unix)]
        {
            let dir_fd = self
                .open_dir_chain(&segments, rel_dir)?
                .ok_or_else(|| ReaderError::UnsafePath("empty relative dir".into()))?;
            let mut dir = rustix::fs::Dir::new(dir_fd).map_err(|e| ReaderError::Io {
                path: rel_dir.to_string(),
                source: std::io::Error::from(e),
            })?;
            let mut names = Vec::new();
            for entry in &mut dir {
                let entry = entry.map_err(|e| ReaderError::Io {
                    path: rel_dir.to_string(),
                    source: std::io::Error::from(e),
                })?;
                let name_bytes = entry.file_name().to_bytes();
                if name_bytes == b"." || name_bytes == b".." {
                    continue;
                }
                if let Ok(name) = std::str::from_utf8(name_bytes) {
                    names.push(name.to_string());
                }
            }
            Ok(names)
        }

        #[cfg(not(unix))]
        {
            let mut cur = self.path.clone();
            for &seg in &segments {
                cur.push(seg);
                verify_directory_component_non_unix(&cur)?;
            }
            let entries = fs::read_dir(&cur).map_err(|e| ReaderError::Io {
                path: cur.display().to_string(),
                source: e,
            })?;
            let mut names = Vec::new();
            for entry in entries {
                let entry = entry.map_err(|e| ReaderError::Io {
                    path: cur.display().to_string(),
                    source: e,
                })?;
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
            Ok(names)
        }
    }

    #[cfg(unix)]
    fn open_dir_chain(
        &self,
        dir_segs: &[&str],
        full_rel: &str,
    ) -> Result<Option<rustix::fd::OwnedFd>, ReaderError> {
        use rustix::fd::AsFd;
        use rustix::fs::{FileType, Mode, OFlags, fstat, openat};

        let mut owned: Option<rustix::fd::OwnedFd> = None;
        for &dir_seg in dir_segs {
            let parent = owned.as_ref().map_or(self.dir_fd.as_fd(), AsFd::as_fd);
            let next = openat(
                parent,
                dir_seg,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|e| map_rustix_error(full_rel, e))?;
            let st = fstat(&next).map_err(|e| ReaderError::Io {
                path: full_rel.to_string(),
                source: std::io::Error::from(e),
            })?;
            if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
                return Err(ReaderError::UnsafeFileType(format!(
                    "'{dir_seg}' in '{full_rel}' is not a directory"
                )));
            }
            owned = Some(next);
        }
        Ok(owned)
    }
}

/// Verify that `root` exists, is a real directory, and is not a symlink or
/// reparse point.
pub fn validate_root_dir(root: &Path) -> Result<(), ReaderError> {
    SafeRoot::open(root.to_path_buf()).map(|_| ())
}

/// Read a regular file strictly inside `root` without following symlinks,
/// without blocking on FIFOs, and enforcing `max_bytes`.
pub fn read_regular_file_bounded(
    root: &Path,
    rel_path: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, ReaderError> {
    let safe_root = SafeRoot::open(root.to_path_buf())?;
    safe_root.read_regular_file_bounded(rel_path, max_bytes)
}

/// Check whether a regular file exists strictly inside `root` (without following
/// symlinks).
pub fn regular_file_exists_safe(root: &Path, rel_path: &str) -> Result<bool, ReaderError> {
    let safe_root = SafeRoot::open(root.to_path_buf())?;
    safe_root.regular_file_exists_safe(rel_path)
}

fn read_file_bounded(
    file: fs::File,
    size_hint: u64,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, ReaderError> {
    let cap_hint = usize::try_from(size_hint).unwrap_or(0).min(max_bytes);
    let mut buf = Vec::with_capacity(cap_hint);
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| ReaderError::Io {
            path: label.to_string(),
            source: e,
        })?;
    if buf.len() > max_bytes {
        return Err(ReaderError::Format(AtlasFormatError::WireCapExceeded {
            actual: buf.len(),
            max: max_bytes,
        }));
    }
    Ok(buf)
}

fn strip_trailing_separators(path: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let mut bytes = path.as_os_str().as_bytes();
        while bytes.len() > 1 && bytes.ends_with(b"/") {
            bytes = &bytes[..bytes.len() - 1];
        }
        PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        path.to_path_buf()
    }
}

#[cfg(unix)]
fn map_rustix_error(label: &str, err: rustix::io::Errno) -> ReaderError {
    use rustix::io::Errno;
    if err == Errno::NOENT {
        return ReaderError::MissingFile(label.to_string());
    }
    if err == Errno::LOOP || err == Errno::NOTDIR || err == Errno::ISDIR {
        return ReaderError::UnsafeFileType(format!(
            "refused symlink or non-regular file at '{label}' ({err})"
        ));
    }
    ReaderError::Io {
        path: label.to_string(),
        source: std::io::Error::from(err),
    }
}

#[cfg(not(unix))]
fn verify_directory_component_non_unix(path: &Path) -> Result<(), ReaderError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ReaderError::MissingFile(path.display().to_string()));
        }
        Err(e) => {
            return Err(ReaderError::Io {
                path: path.display().to_string(),
                source: e,
            });
        }
    };
    check_not_symlink_or_reparse(&meta, path)?;
    if !meta.file_type().is_dir() {
        return Err(ReaderError::UnsafeFileType(format!(
            "'{}' is not a directory",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(not(unix))]
fn open_and_read_regular_file_non_unix(
    path: &Path,
    max_bytes: usize,
) -> Result<Vec<u8>, ReaderError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ReaderError::MissingFile(path.display().to_string()));
        }
        Err(e) => {
            return Err(ReaderError::Io {
                path: path.display().to_string(),
                source: e,
            });
        }
    };
    check_not_symlink_or_reparse(&meta, path)?;
    if !meta.file_type().is_file() {
        return Err(ReaderError::UnsafeFileType(format!(
            "'{}' is not a regular file",
            path.display()
        )));
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .open(path)
        .map_err(|e| ReaderError::Io {
            path: path.display().to_string(),
            source: e,
        })?;
    let fd_meta = file.metadata().map_err(|e| ReaderError::Io {
        path: path.display().to_string(),
        source: e,
    })?;
    if !fd_meta.file_type().is_file() {
        return Err(ReaderError::UnsafeFileType(format!(
            "'{}' is not a regular file",
            path.display()
        )));
    }
    if fd_meta.len() > max_bytes as u64 {
        return Err(ReaderError::Format(AtlasFormatError::WireCapExceeded {
            actual: usize::try_from(fd_meta.len()).unwrap_or(usize::MAX),
            max: max_bytes,
        }));
    }
    read_file_bounded(file, fd_meta.len(), max_bytes, &path.display().to_string())
}

fn check_not_symlink_or_reparse(meta: &fs::Metadata, path: &Path) -> Result<(), ReaderError> {
    if meta.file_type().is_symlink() {
        return Err(ReaderError::UnsafeFileType(format!(
            "refused symlink at '{}'",
            path.display()
        )));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(ReaderError::UnsafeFileType(format!(
                "refused Windows reparse point at '{}'",
                path.display()
            )));
        }
    }
    Ok(())
}

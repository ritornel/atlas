//! An optional side file of the links a build used: which albums got something from which
//! Discogs entry. The atlas itself does not say it for every link, and both the measurement
//! of wrong links and `bench-churn` need it.
//!
//! One tab-separated line for each use: the album (`m:<uuid>`), a letter and a Discogs ID.
//! A link can have several lines.
//!
//! | Letter | The album got | ID |
//! |---|---|---|
//! | `m` | what a master says about itself, such as its genres | master |
//! | `e` | the rows of a release, by way of its master | master |
//! | `r` | the rows of a release: one without a master, or the one edition the album is | release |
//! | `s` | its share of the credits of a set | release |
//! | `v` | the credits of one volume of it | release |
//! | `a` | nothing: the release only opens the album, and has no record of its own | release |

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;

use crate::error::CompilerError;

/// How a build used a link, as the letter of its line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkUse {
    Master,
    ReleaseOfMaster,
    Release,
    Set,
    Volume,
    Address,
}

impl LinkUse {
    const fn letter(self) -> char {
        match self {
            Self::Master => 'm',
            Self::ReleaseOfMaster => 'e',
            Self::Release => 'r',
            Self::Set => 's',
            Self::Volume => 'v',
            Self::Address => 'a',
        }
    }
}

/// Writes the side file, or nothing if none was asked for.
#[derive(Debug, Default)]
pub struct LinkLog(Option<OpenLog>);

#[derive(Debug)]
struct OpenLog {
    path: PathBuf,
    /// Beside `path`, and gone if the build fails.
    file: BufWriter<NamedTempFile>,
}

impl LinkLog {
    /// Never writes over a file, since it could be anything, such as an input of the build.
    pub fn create(path: Option<&Path>) -> Result<Self, CompilerError> {
        let Some(path) = path else {
            return Ok(Self(None));
        };
        if path.exists() {
            return Err(CompilerError::InvalidArgs(format!(
                "{} exists: the link log needs a new file",
                path.display()
            )));
        }
        let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty());
        let file = NamedTempFile::new_in(dir.unwrap_or(Path::new(".")))
            .map_err(|e| CompilerError::io(path.display().to_string(), e))?;
        Ok(Self(Some(OpenLog {
            path: path.to_owned(),
            file: BufWriter::new(file),
        })))
    }

    pub fn write(&mut self, album: &str, used: LinkUse, id: u32) -> Result<(), CompilerError> {
        let Some(log) = &mut self.0 else {
            return Ok(());
        };
        writeln!(log.file, "{album}\t{}\t{id}", used.letter())
            .map_err(|e| CompilerError::io(log.path.display().to_string(), e))
    }

    /// Gives the file its name, which it has only if every line is in it.
    pub fn finish(self) -> Result<(), CompilerError> {
        let Some(log) = self.0 else {
            return Ok(());
        };
        let whole = log.file.into_inner().map_err(|e| e.into_error());
        whole
            .and_then(|file| Ok(file.persist_noclobber(&log.path)?))
            .map(drop)
            .map_err(|e| CompilerError::io(log.path.display().to_string(), e))
    }
}

/// Which MusicBrainz albums (`m:<uuid>`) a build made from which Discogs entries, as its link
/// log has it. A set or a volume only lends an album credits, so neither is here.
#[derive(Debug, Default)]
pub struct LinkedAlbums {
    by_master: HashMap<u32, Vec<String>>,
    by_release: HashMap<u32, Vec<String>>,
    only_open: HashSet<u32>,
    master_of: HashMap<String, u32>,
}

impl LinkedAlbums {
    pub fn load(path: &Path) -> Result<Self, CompilerError> {
        let name = path.display().to_string();
        let file = File::open(path).map_err(|e| CompilerError::io(&name, e))?;
        let mut linked = Self::default();
        for (n, line) in BufReader::with_capacity(1 << 20, file).lines().enumerate() {
            let line = line.map_err(|e| CompilerError::io(&name, e))?;
            linked.add(&line).ok_or_else(|| {
                CompilerError::InvalidArgs(format!("{name}:{}: not a line of a link log", n + 1))
            })?;
        }
        for albums in linked
            .by_master
            .values_mut()
            .chain(linked.by_release.values_mut())
        {
            albums.sort_unstable();
            albums.dedup();
        }
        Ok(linked)
    }

    fn add(&mut self, line: &str) -> Option<()> {
        let (album, rest) = line.split_once('\t')?;
        let (used, id) = rest.split_once('\t')?;
        let id: u32 = id.parse().ok()?;
        if !album.starts_with("m:") {
            return None;
        }
        match used {
            "m" => {
                self.master_of.insert(album.to_owned(), id);
                self.by_master.entry(id).or_default().push(album.to_owned());
            }
            "r" => self
                .by_release
                .entry(id)
                .or_default()
                .push(album.to_owned()),
            "a" => {
                self.only_open.insert(id);
            }
            // Repeats an `m`, or is no link.
            "e" | "s" | "v" => {}
            _ => return None,
        }
        Some(())
    }

    pub fn of_master(&self, id: u32) -> &[String] {
        self.by_master.get(&id).map_or(&[], Vec::as_slice)
    }

    pub fn of_release(&self, id: u32) -> &[String] {
        self.by_release.get(&id).map_or(&[], Vec::as_slice)
    }

    /// Whether a release without a master has no record: it opens an album that has nothing
    /// from it.
    pub fn only_opens(&self, id: u32) -> bool {
        self.only_open.contains(&id)
    }

    /// The master that an album has its Discogs credits from. An album without one has them
    /// from its releases.
    pub fn master_of(&self, album: &str) -> Option<u32> {
        self.master_of.get(album).copied()
    }

    pub fn len(&self) -> usize {
        let released = self.by_release.values().flatten();
        let others = released.filter(|album| !self.master_of.contains_key(*album));
        self.master_of.len() + others.collect::<HashSet<_>>().len()
    }

    pub fn is_empty(&self) -> bool {
        self.master_of.is_empty() && self.by_release.is_empty()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_log_takes_its_name_when_it_is_whole_and_never_another_files() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("links.tsv");
        let mut log = LinkLog::create(Some(&path)).unwrap();
        log.write("m:a", LinkUse::Master, 10).unwrap();
        log.write("m:a", LinkUse::ReleaseOfMaster, 10).unwrap();
        log.write("m:b", LinkUse::Release, 7).unwrap();
        log.write("m:c", LinkUse::Release, 7).unwrap();
        log.write("m:d", LinkUse::Set, 8).unwrap();
        log.write("m:d", LinkUse::Address, 9).unwrap();
        assert!(!path.exists());
        log.finish().unwrap();

        let linked = LinkedAlbums::load(&path).unwrap();
        assert_eq!(linked.of_master(10), ["m:a"]);
        assert_eq!(linked.master_of("m:a"), Some(10));
        assert_eq!(linked.of_release(7), ["m:b", "m:c"]);
        assert!(linked.of_release(8).is_empty() && !linked.only_opens(8));
        assert!(linked.of_release(9).is_empty() && linked.only_opens(9));
        assert_eq!(linked.len(), 3);

        let before = std::fs::read(&path).unwrap();
        assert!(LinkLog::create(Some(&path)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);

        // Two builds with one log: the one that ends last changes nothing.
        let other = tmp.path().join("other.tsv");
        let mut logs = [(); 2].map(|()| LinkLog::create(Some(&other)).unwrap());
        logs[0].write("m:a", LinkUse::Master, 1).unwrap();
        logs[1].write("m:b", LinkUse::Master, 2).unwrap();
        let [first, second] = logs;
        first.finish().unwrap();
        assert!(second.finish().is_err());
        assert_eq!(std::fs::read(&other).unwrap(), b"m:a\tm\t1\n");
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 2);

        std::fs::write(&path, "m:a\tx\t10\n").unwrap();
        assert!(LinkedAlbums::load(&path).is_err());
    }
}

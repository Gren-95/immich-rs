//! `--hash-cache`: checksums kept between runs, so files that did not change are not read again.
//!
//! A checksum counts only while the file's size, modification time and change time are all the
//! same. The change time cannot be set by programs, so an edit that puts the old modification time
//! back is noticed too.

use std::collections::HashMap;
use std::fs::{self, Metadata, OpenOptions};
use std::io::{self, BufWriter, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The first line; a file that starts otherwise is not read.
const HEADER: &str = "immich-rs hashes 1";
/// A file changed this recently may change again within the same tick of its clock.
const SETTLED_AFTER: i128 = 2_000_000_000;
/// A long first run keeps what it has so far this often, in case it is stopped.
const SAVE_EVERY: Duration = Duration::from_secs(30);

/// What tells a changed file from an unchanged one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    size: u64,
    modified: i128,
    changed: i128,
}

impl Stamp {
    #[cfg(not(unix))]
    pub fn of(metadata: &Metadata) -> Self {
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok());
        Stamp {
            size: metadata.len(),
            modified: modified.map_or(0, |since| i128::try_from(since.as_nanos()).unwrap_or(0)),
            changed: 0,
        }
    }

    #[cfg(unix)]
    pub fn of(metadata: &Metadata) -> Self {
        let nanos = |seconds: i64, nanos: i64| i128::from(seconds) * 1_000_000_000 + i128::from(nanos);
        Stamp {
            size: metadata.len(),
            modified: nanos(metadata.mtime(), metadata.mtime_nsec()),
            changed: nanos(metadata.ctime(), metadata.ctime_nsec()),
        }
    }

    /// Whether the file had been left alone for a moment at `now`.
    fn is_settled(&self, now: i128) -> bool {
        now - self.modified.max(self.changed) > SETTLED_AFTER
    }
}

fn now() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| i128::try_from(since.as_nanos()).unwrap_or(0))
}

pub struct HashCache {
    file: PathBuf,
    /// Absolute path -> its stamp and checksum.
    entries: HashMap<String, (Stamp, String)>,
    is_dirty: bool,
    saved_at: Instant,
}

/// `$XDG_CACHE_HOME/immich-rs/hashes`, or below `~/.cache`.
fn default_file() -> Option<PathBuf> {
    let absolute = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let base = absolute("XDG_CACHE_HOME").or_else(|| absolute("HOME").map(|home| home.join(".cache")))?;
    Some(base.join("immich-rs").join("hashes"))
}

/// `<checksum> <size> <modified> <changed> <path>`; the path comes last, as it may hold spaces.
fn parse_line(line: &str) -> Option<(String, (Stamp, String))> {
    let mut parts = line.splitn(5, ' ');
    let checksum = parts.next()?;
    if checksum.len() != 40 || !checksum.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let stamp = Stamp {
        size: parts.next()?.parse().ok()?,
        modified: parts.next()?.parse().ok()?,
        changed: parts.next()?.parse().ok()?,
    };
    Some((parts.next()?.to_string(), (stamp, checksum.to_string())))
}

impl HashCache {
    /// The cache in its usual place. One that cannot be read starts empty.
    pub fn open() -> Option<Self> {
        default_file().map(Self::open_at)
    }

    fn open_at(file: PathBuf) -> Self {
        let text = fs::read_to_string(&file).unwrap_or_default();
        let mut lines = text.lines();
        let entries = if lines.next() == Some(HEADER) {
            lines.filter_map(parse_line).collect()
        } else {
            HashMap::new()
        };
        HashCache {
            file,
            entries,
            is_dirty: false,
            saved_at: Instant::now(),
        }
    }

    /// The checksum of an unchanged file.
    pub fn get(&self, path: &str, stamp: Stamp) -> Option<String> {
        let (kept, checksum) = self.entries.get(path)?;
        (*kept == stamp).then(|| checksum.clone())
    }

    /// Keeps a checksum, given the file's stamp before and after it was read.
    pub fn put(&mut self, path: &str, before: Stamp, after: Stamp, checksum: &str) {
        self.put_at(path, before, after, checksum, now());
    }

    fn put_at(&mut self, path: &str, before: Stamp, after: Stamp, checksum: &str, now: i128) {
        if before != after || !after.is_settled(now) || path.contains(['\n', '\r']) {
            return;
        }
        self.entries.insert(path.to_string(), (after, checksum.to_string()));
        self.is_dirty = true;
        if self.saved_at.elapsed() >= SAVE_EVERY {
            self.save();
        }
    }

    /// Writes the cache if it changed, without the files that are gone. A cache that cannot be
    /// written only costs time, so it never stops an upload.
    pub fn save(&mut self) {
        if !self.is_dirty {
            return;
        }
        self.entries.retain(|path, _| Path::new(path).exists());
        if let Err(error) = self.write() {
            eprintln!("Could not save the hash cache {}: {error}", self.file.display());
        }
        self.is_dirty = false;
        self.saved_at = Instant::now();
    }

    /// Beside the old one first, so a run that is cut off leaves the old one whole.
    fn write(&self) -> io::Result<()> {
        if let Some(folder) = self.file.parent() {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            builder.mode(0o700);
            builder.create(folder)?;
        }
        let new = self.file.with_extension(format!("{}.new", std::process::id()));
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut out = BufWriter::new(options.open(&new)?);
        let written = (|| {
            writeln!(out, "{HEADER}")?;
            for (path, (stamp, checksum)) in &self.entries {
                writeln!(
                    out,
                    "{checksum} {} {} {} {path}",
                    stamp.size, stamp.modified, stamp.changed
                )?;
            }
            out.flush()?;
            fs::rename(&new, &self.file)
        })();
        if written.is_err() {
            let _ = fs::remove_file(&new);
        }
        written
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHECKSUM: &str = "a9993e364706816aba3e25717850c26c9cd0d89d";

    fn stamp(size: u64, changed: i128) -> Stamp {
        Stamp {
            size,
            modified: 5,
            changed,
        }
    }

    #[test]
    fn keeps_checksums_of_unchanged_files_between_runs() {
        let dir = std::env::temp_dir().join(format!("immich-rs-cache-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        let photo = dir.join("my photo.jpg");
        fs::write(&photo, b"abc").expect("write photo");
        let (photo, gone) = (photo.to_string_lossy().into_owned(), "/gone/x.jpg");
        let file = dir.join("sub").join("hashes");

        let later = 10 * SETTLED_AFTER;
        let mut cache = HashCache::open_at(file.clone());
        cache.put_at(&photo, stamp(3, 7), stamp(3, 7), CHECKSUM, later);
        cache.put_at(gone, stamp(3, 7), stamp(3, 7), CHECKSUM, later);
        cache.save();

        let kept = HashCache::open_at(file.clone());
        let mode = fs::metadata(&file).expect("cache file").mode() & 0o777;
        fs::write(&file, "something else").expect("damage the cache");
        let damaged = HashCache::open_at(file);
        fs::remove_dir_all(&dir).expect("remove temp dir");
        assert_eq!(kept.get(&photo, stamp(3, 7)).as_deref(), Some(CHECKSUM));
        assert_eq!(kept.get(&photo, stamp(4, 7)), None, "another size");
        assert_eq!(
            kept.get(&photo, stamp(3, 8)),
            None,
            "changed, modification time put back"
        );
        assert_eq!(kept.entries.len(), 1, "files that are gone are left out");
        assert_eq!(mode, 0o600);
        assert!(damaged.entries.is_empty());
    }

    #[test]
    fn leaves_out_files_that_may_still_change() {
        let mut cache = HashCache::open_at(PathBuf::from("/nonexistent/hashes"));
        cache.put_at("/a", stamp(3, 7), stamp(4, 7), CHECKSUM, 10 * SETTLED_AFTER);
        cache.put_at("/b", stamp(3, 7), stamp(3, 7), CHECKSUM, 100);
        cache.put_at("/c\nd", stamp(3, 7), stamp(3, 7), CHECKSUM, 10 * SETTLED_AFTER);
        assert!(cache.entries.is_empty());
    }
}
